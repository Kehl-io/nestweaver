//! Bounded aggregation of note- and section-level tag memberships (nw-1061).
use crate::db::GraphStore;
use crate::error::StoreError;
use crate::read::extract_string;
use lbug::{LogicalType, Value};

/// Exact focus counts and bounded co-tag counts, in one read transaction.
/// The bounded result contains at most `limit` distinct tag names; the flag
/// reports omitted rows or oversized names, not a lower-bound focus count.
pub type FocusTagCounts = (usize, usize, Vec<(String, usize)>, bool);
pub type AllFocusTagCounts = (
    Vec<(String, usize, usize)>,
    Vec<(String, String, usize)>,
    bool,
    bool,
);

fn count_value(row: &[Value], index: usize) -> Result<usize, StoreError> {
    match row.get(index) {
        Some(Value::Int64(value)) => {
            usize::try_from(*value).map_err(|_| StoreError::Query("negative tag count".into()))
        }
        other => Err(StoreError::Query(format!("invalid tag count: {other:?}"))),
    }
}

impl GraphStore {
    /// Exact hierarchical counts for every distinct tag and bounded co-tag
    /// rows for the leading focuses. Both populations share one read snapshot.
    /// A carrier with several descendant tags contributes once to a parent.
    pub fn all_focus_tag_counts(
        &self,
        limit: usize,
        co_focus_limit: usize,
        pair_limit: usize,
    ) -> Result<AllFocusTagCounts, StoreError> {
        let limit = limit.min(500);
        let co_focus_limit = co_focus_limit.min(32);
        let pair_limit = pair_limit.min(20_000);
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION READ ONLY")
            .map_err(|e| StoreError::Query(format!("begin all-tag snapshot: {e}")))?;
        let result = (|| {
            let names_query = format!(
                "MATCH (n:Note) OPTIONAL MATCH (n)-[:NOTE_TAGGED_WITH]->(direct:Tag) \
                 OPTIONAL MATCH (n)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(section:Tag) \
                 WITH n, collect(DISTINCT direct.name) + collect(DISTINCT section.name) AS tags \
                 UNWIND tags AS tag WITH DISTINCT lower(tag) AS name \
                 RETURN name ORDER BY name LIMIT {}",
                limit.saturating_add(1)
            );
            Self::check_read_deadline()?;
            let mut names = conn
                .query(&names_query)
                .map_err(|e| StoreError::Query(format!("list tag aggregation keys: {e}")))?
                .map(|row| extract_string(&row, 0))
                .collect::<Result<Vec<_>, _>>()?;
            let mut population_cut = names.len() > limit;
            names.truncate(limit);
            if names.is_empty() {
                return Ok((Vec::new(), Vec::new(), population_cut, false));
            }
            let focuses = Value::List(
                LogicalType::String,
                names.iter().cloned().map(Value::String).collect(),
            );
            let counts_query = "MATCH (n:Note) \
                OPTIONAL MATCH (n)-[:NOTE_TAGGED_WITH]->(direct:Tag) \
                OPTIONAL MATCH (n)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(section:Tag) \
                WITH n, collect(DISTINCT direct.name) + collect(DISTINCT section.name) AS tags \
                UNWIND $focuses AS focus UNWIND tags AS candidate \
                WITH n, focus, candidate \
                WHERE lower(candidate) = focus OR lower(candidate) STARTS WITH (focus + '/') \
                RETURN focus, count(DISTINCT n.uid), \
                    count(DISTINCT CASE WHEN lower(candidate) = focus THEN n.uid ELSE NULL END) \
                ORDER BY focus";
            Self::check_read_deadline()?;
            let mut stmt = conn
                .prepare(counts_query)
                .map_err(|e| StoreError::Query(format!("prepare all tag counts: {e}")))?;
            let rows = conn
                .execute(&mut stmt, vec![("focuses", focuses)])
                .map_err(|e| StoreError::Query(format!("read all tag counts: {e}")))?;
            let mut counts = Vec::new();
            for row in rows {
                Self::check_read_deadline()?;
                counts.push((
                    extract_string(&row, 0)?,
                    count_value(&row, 1)?,
                    count_value(&row, 2)?,
                ));
            }
            counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let focus_names: Vec<String> = counts
                .iter()
                .take(co_focus_limit)
                .map(|(name, _, _)| name.clone())
                .collect();
            let mut co_tags = Vec::new();
            let mut co_tag_cut = false;
            if !focus_names.is_empty() && pair_limit > 0 {
                let focus_values = Value::List(
                    LogicalType::String,
                    focus_names.into_iter().map(Value::String).collect(),
                );
                let co_query = format!(
                    "MATCH (n:Note) \
                     OPTIONAL MATCH (n)-[:NOTE_TAGGED_WITH]->(direct:Tag) \
                     OPTIONAL MATCH (n)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(section:Tag) \
                     WITH n, collect(DISTINCT direct.name) + collect(DISTINCT section.name) AS tags \
                     UNWIND $focuses AS focus UNWIND tags AS matched \
                     WITH n, tags, focus, matched \
                     WHERE lower(matched) = focus OR lower(matched) STARTS WITH (focus + '/') \
                     WITH DISTINCT n, tags, focus UNWIND tags AS tag \
                     WITH n, focus, tag WHERE size(tag) <= 512 \
                     RETURN focus, tag, count(DISTINCT n.uid) AS total \
                     ORDER BY focus, total DESC, tag LIMIT {}",
                    pair_limit.saturating_add(1)
                );
                Self::check_read_deadline()?;
                let mut stmt = conn
                    .prepare(&co_query)
                    .map_err(|e| StoreError::Query(format!("prepare all co-tags: {e}")))?;
                let rows = conn
                    .execute(&mut stmt, vec![("focuses", focus_values)])
                    .map_err(|e| StoreError::Query(format!("read all co-tags: {e}")))?;
                for row in rows {
                    Self::check_read_deadline()?;
                    co_tags.push((
                        extract_string(&row, 0)?,
                        extract_string(&row, 1)?,
                        count_value(&row, 2)?,
                    ));
                }
                co_tag_cut |= co_tags.len() > pair_limit;
                co_tags.truncate(pair_limit);
            }
            let oversized = conn
                .query("MATCH (t:Tag) WHERE size(t.name) > 512 RETURN count(*)")
                .map_err(|e| StoreError::Query(format!("check tag aggregation size: {e}")))?;
            for row in oversized {
                if count_value(&row, 0)? > 0 {
                    population_cut = true;
                    co_tag_cut = true;
                }
            }
            Ok((counts, co_tags, population_cut, co_tag_cut))
        })();
        match result {
            Ok(value) => {
                conn.query("COMMIT")
                    .map_err(|e| StoreError::Query(format!("commit all-tag snapshot: {e}")))?;
                Ok(value)
            }
            Err(error) => {
                if let Err(rollback) = conn.query("ROLLBACK") {
                    tracing::warn!(%rollback, "rollback failed after all-tag aggregation error");
                }
                Err(error)
            }
        }
    }

    pub fn focus_tag_counts(
        &self,
        focus: &str,
        limit: usize,
    ) -> Result<FocusTagCounts, StoreError> {
        let limit = limit.min(2000);
        let conn = self.conn()?;
        conn.query("BEGIN TRANSACTION READ ONLY")
            .map_err(|e| StoreError::Query(format!("begin tag snapshot: {e}")))?;
        let result = (|| {
            let prefix = format!("{focus}/");
            let base = "MATCH (n:Note) \
                OPTIONAL MATCH (n)-[:NOTE_TAGGED_WITH]->(direct:Tag) \
                OPTIONAL MATCH (n)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(section:Tag) \
                WITH n, collect(DISTINCT direct.name) + collect(DISTINCT section.name) AS tags \
                UNWIND tags AS focus \
                WITH DISTINCT n, tags, focus \
                WHERE lower(focus) = $focus OR lower(focus) STARTS WITH $prefix ";
            Self::check_read_deadline()?;
            let count_query = format!(
                "{base} RETURN count(DISTINCT n.uid), count(DISTINCT CASE WHEN lower(focus) = $focus THEN n.uid ELSE NULL END)"
            );
            let mut stmt = conn
                .prepare(&count_query)
                .map_err(|e| StoreError::Query(format!("prepare tag counts: {e}")))?;
            let rows = conn
                .execute(
                    &mut stmt,
                    vec![
                        ("focus", Value::String(focus.to_owned())),
                        ("prefix", Value::String(prefix.clone())),
                    ],
                )
                .map_err(|e| StoreError::Query(format!("read tag counts: {e}")))?;
            let mut count = 0;
            let mut exact = 0;
            for row in rows {
                count = count_value(&row, 0)?;
                exact = count_value(&row, 1)?;
            }
            Self::check_read_deadline()?;
            let tags_query = format!(
                "{base} WITH DISTINCT n, tags UNWIND tags AS tag WITH n, tag WHERE size(tag) <= 512 RETURN tag, count(DISTINCT n.uid) AS total ORDER BY total DESC, tag LIMIT {}",
                limit.saturating_add(1)
            );
            let mut stmt = conn
                .prepare(&tags_query)
                .map_err(|e| StoreError::Query(format!("prepare co-tags: {e}")))?;
            let rows = conn
                .execute(
                    &mut stmt,
                    vec![
                        ("focus", Value::String(focus.to_owned())),
                        ("prefix", Value::String(prefix)),
                    ],
                )
                .map_err(|e| StoreError::Query(format!("read co-tags: {e}")))?;
            let mut tags = Vec::new();
            for row in rows {
                Self::check_read_deadline()?;
                tags.push((extract_string(&row, 0)?, count_value(&row, 1)?));
            }
            let mut truncated = tags.len() > limit;
            tags.truncate(limit);
            // Any overlong tag is conservatively disclosed as a cut. It may
            // be outside this focus, but must never make an incomplete list
            // appear complete.
            let oversized = conn
                .query("MATCH (t:Tag) WHERE size(t.name) > 512 RETURN count(*)")
                .map_err(|e| StoreError::Query(format!("check tag size: {e}")))?;
            for row in oversized {
                truncated |= count_value(&row, 0)? > 0;
            }
            Ok((count, exact, tags, truncated))
        })();
        match result {
            Ok(value) => {
                conn.query("COMMIT")
                    .map_err(|e| StoreError::Query(format!("commit tag snapshot: {e}")))?;
                Ok(value)
            }
            Err(error) => {
                if let Err(rollback) = conn.query("ROLLBACK") {
                    tracing::warn!(%rollback, "rollback failed after tag aggregation error");
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
#[test]
fn grouped_tags_union_note_and_section_membership_before_counting() {
    let store = GraphStore::in_memory().unwrap();
    let conn = store.conn().unwrap();
    for query in [
        "CREATE (:Note {uid: 'n1'}), (:Note {uid: 'n2'}), (:Section {uid: 's1'}), (:Tag {uid: 't1', name: 'focus'}), (:Tag {uid: 't2', name: 'focus/child'}), (:Tag {uid: 't3', name: 'other'})",
        "MATCH (n:Note {uid:'n1'}), (s:Section {uid:'s1'}), (t:Tag {uid:'t1'}) CREATE (n)-[:NOTE_HAS_SECTION]->(s), (n)-[:NOTE_TAGGED_WITH]->(t), (s)-[:SECTION_TAGGED_WITH]->(t)",
        "MATCH (n:Note {uid:'n1'}), (t:Tag {uid:'t3'}) CREATE (n)-[:NOTE_TAGGED_WITH]->(t)",
        "MATCH (n:Note {uid:'n2'}), (t:Tag {uid:'t2'}) CREATE (n)-[:NOTE_TAGGED_WITH]->(t)",
    ] {
        conn.query(query).unwrap();
    }
    // Select notes once even when a focus is present both on a note and its
    // section. The result is grouped by tag, not by membership edge.
    let rows = conn
        .query(
            "MATCH (n:Note) \
         OPTIONAL MATCH (n)-[:NOTE_TAGGED_WITH]->(direct:Tag) \
         OPTIONAL MATCH (n)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(section:Tag) \
         WITH n, collect(DISTINCT direct.name) + collect(DISTINCT section.name) AS tags \
         UNWIND tags AS focus \
         WITH DISTINCT n, tags, focus \
         WHERE focus = 'focus' OR focus STARTS WITH 'focus/' \
         WITH DISTINCT n, tags \
         UNWIND tags AS tag \
         RETURN tag, count(DISTINCT n.uid) ORDER BY tag",
        )
        .unwrap();
    let counts: std::collections::BTreeMap<_, _> = rows
        .map(|row| {
            let tag = extract_string(&row, 0).unwrap();
            let count = match row.get(1) {
                Some(Value::Int64(count)) => *count,
                other => panic!("unexpected count {other:?}"),
            };
            (tag, count)
        })
        .collect();
    assert_eq!(counts.get("focus"), Some(&1));
    assert_eq!(counts.get("focus/child"), Some(&1));
    assert_eq!(counts.get("other"), Some(&1));
    let mut total = conn
        .query(
            "MATCH (n:Note) \
         OPTIONAL MATCH (n)-[:NOTE_TAGGED_WITH]->(direct:Tag) \
         OPTIONAL MATCH (n)-[:NOTE_HAS_SECTION]->(:Section)-[:SECTION_TAGGED_WITH]->(section:Tag) \
         WITH n, collect(DISTINCT direct.name) + collect(DISTINCT section.name) AS tags \
         UNWIND tags AS focus \
         WITH n, focus WHERE focus = 'focus' OR focus STARTS WITH 'focus/' \
         RETURN count(DISTINCT n.uid)",
        )
        .unwrap();
    assert!(matches!(
        total.next().unwrap().first(),
        Some(Value::Int64(2))
    ));
    drop(total);
    drop(conn);
    let (count, exact, tags, cut) = store.focus_tag_counts("focus", 20).unwrap();
    assert_eq!((count, exact, cut), (2, 1, false));
    assert!(tags.contains(&("other".to_string(), 1)));
    let (count, exact, tags, cut) = store.focus_tag_counts("focus", 1).unwrap();
    assert_eq!((count, exact, tags.len(), cut), (2, 1, 1, true));
    let (all_counts, co_tags, population_cut, co_tag_cut) =
        store.all_focus_tag_counts(20, 2, 1).unwrap();
    assert!(!population_cut);
    assert!(
        co_tag_cut,
        "the deliberately narrow pair limit is disclosed"
    );
    assert!(all_counts.contains(&("focus".into(), 2, 1)));
    // n2 has this tag directly, so it contributes to both the hierarchical
    // total and the exact-membership count.
    assert!(all_counts.contains(&("focus/child".into(), 1, 1)));
    assert!(co_tags.len() <= 1);
}
