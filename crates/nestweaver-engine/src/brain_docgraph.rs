//! Feature F9: first-class document-graph operations over the markdown/vault
//! graph (wikilinks, tags, notes).
//!
//! These functions promote queries that skills previously reimplemented in
//! ad-hoc shell into reusable engine helpers, surfaced as `brain_*` MCP tools
//! and `brain` CLI subcommands. Each is graceful on an empty / no-vault DB:
//! it returns an empty result rather than erroring.

use std::collections::HashMap;

use anyhow::Result;
use nestweaver_store::{BrokenWikilinkRow, GraphStore, NoteLite};
use serde::{Deserialize, Serialize};

use crate::clustering;

/// Default allowlist of index / MOC notes excluded from orphan detection.
/// Matched case-insensitively against the note's file path and title; entries
/// without an extension (e.g. "MOC") match as a substring of either.
pub const DEFAULT_ORPHAN_ALLOWLIST: &[&str] = &[
    "Projects.md",
    "_brain/index.md",
    "index.md",
    "README.md",
    "MOC",
];

// ── 1. broken links ──────────────────────────────────────────────────────────

/// A wikilink that resolved at less than full confidence, or not at all.
///
/// Three kinds share this row, told apart by [`BrokenLink::is_unresolved`]
/// and [`BrokenLink::is_ambiguous`]: a link that points at nothing and one
/// that names several notes are BROKEN; a link that resolved to ONE note by a
/// fuzzier tier (a stem shared by several notes and narrowed by folder
/// proximity, a path whose basename alone matched, an alias) is low
/// confidence and not broken. Confidence encodes WHICH RESOLVER TIER matched,
/// not how likely the link is to be wrong, and an exact, unique name match
/// resolves at 1.0 and never appears here. Reporting lower-tier resolutions
/// as "broken" alongside links that point at nothing told callers that three
/// quarters of a healthy vault was broken.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrokenLink {
    pub source_uid: String,
    pub source_path: String,
    pub wikilink_text: String,
    pub confidence: f32,
    pub suggested_target_uids: Vec<String>,
    /// nw-362(a). How many notes matched before `max_suggestions` cut.
    ///
    /// The cap applies INSIDE a row, so the row is where it has to be
    /// disclosed — the top-level `returned`/`total`/`truncated` triple
    /// (`ced4305b`) bounds a different list and cannot see this one. Equal to
    /// `suggested_target_uids.len()` when nothing was cut, so a row that
    /// genuinely had five matches is distinguishable from a row cut at five,
    /// and `suggested_total > suggested_target_uids.len()` IS this row's
    /// `truncated` — derivable, and therefore not a second field.
    ///
    /// No cause field: there is exactly one cap here, so naming it would name
    /// the knob the caller already passed.
    ///
    /// `#[serde(default)]` for a reply from a daemon older than this field. It
    /// then reads 0, which is below the list length and so is visibly not a
    /// population count, rather than a confident wrong one.
    #[serde(default)]
    pub suggested_total: usize,
    /// The note this link actually points at, when it resolved.
    pub resolved_target_uid: Option<String>,
    /// How many notes the link resolved to: 0 when unresolved, 1 for a
    /// single lower-confidence target, more than 1 when ambiguous.
    ///
    /// `#[serde(default)]` for a reply from a daemon older than this field;
    /// it then reads 0, and [`BrokenLink::is_ambiguous`] stays false.
    #[serde(default)]
    pub candidate_count: usize,
    /// For an unresolved `[[Note#anchor]]` whose note part names an existing
    /// note: the anchor (`Section One`, `^blk1`) that note does not have. The
    /// link is broken because of the heading or block, not the note, and
    /// saying "no such note" sends the reader looking for the wrong thing.
    ///
    /// `#[serde(default)]` for a reply from a daemon older than this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_anchor: Option<String>,
}

impl BrokenLink {
    /// True when the link points at no note at all.
    pub fn is_unresolved(&self) -> bool {
        self.resolved_target_uid.is_none() && !self.is_ambiguous()
    }

    /// True when the link names several notes and none was chosen.
    pub fn is_ambiguous(&self) -> bool {
        self.candidate_count > 1
    }

    /// True when the link is broken: unresolved or ambiguous. A link that
    /// resolved to ONE note at a lower tier is low confidence, not broken.
    pub fn is_broken(&self) -> bool {
        self.is_unresolved() || self.is_ambiguous()
    }
}

/// [`broken_links`] split into the broken links (unresolved or ambiguous)
/// and the low-confidence ones (one target, found by a fuzzier tier), each in
/// the store's severity order.
pub fn split_broken_links(links: Vec<BrokenLink>) -> (Vec<BrokenLink>, Vec<BrokenLink>) {
    links.into_iter().partition(BrokenLink::is_broken)
}

/// The `broken-links` payload, shared by the CLI's direct route and the MCP
/// `brain_broken_links` tool so the two cannot drift.
///
/// `broken_links` holds only broken links (unresolved or ambiguous) and
/// `total` counts them; `low_confidence` is a separate list of links that
/// resolved to one note below full confidence, counted by
/// `low_confidence_total` and not broken. `offset`/`limit` window both lists.
pub fn broken_links_payload(
    store: &GraphStore,
    max_suggestions: usize,
    offset: usize,
    limit: usize,
) -> Result<serde_json::Value> {
    let (broken, low) = split_broken_links(broken_links(store, max_suggestions)?);
    let unresolved = broken.iter().filter(|l| l.is_unresolved()).count();
    let ambiguous = broken.len() - unresolved;
    let window = |rows: Vec<BrokenLink>| -> (Vec<BrokenLink>, usize) {
        let total = rows.len();
        let page = if limit == 0 {
            rows.into_iter().skip(offset).collect()
        } else {
            rows.into_iter().skip(offset).take(limit).collect()
        };
        (page, total)
    };
    let (broken_page, total) = window(broken);
    let (low_page, low_total) = window(low);
    Ok(serde_json::json!({
        "unresolved": unresolved,
        "ambiguous": ambiguous,
        "offset": offset,
        "returned": broken_page.len(),
        "total": total,
        "truncated": broken_page.len() < total,
        "broken_links": broken_page,
        "low_confidence_total": low_total,
        "low_confidence_truncated": low_page.len() < low_total,
        "low_confidence": low_page,
    }))
}

/// Find wikilinks that resolved below full confidence OR not at all, pairing
/// each with up to `max_suggestions` candidate note UIDs whose title fuzzily
/// matches the link text (substring / token overlap).
///
/// Callers wanting genuinely-broken links must filter on
/// [`BrokenLink::is_unresolved`] — a sub-1.0 confidence means "matched at a
/// lower resolver tier", not "wrong". See [`BrokenLink`].
pub fn broken_links(store: &GraphStore, max_suggestions: usize) -> Result<Vec<BrokenLink>> {
    let rows: Vec<BrokenWikilinkRow> = store.broken_wikilinks().map_err(|e| anyhow::anyhow!(e))?;
    if rows.is_empty() {
        return Ok(vec![]);
    }
    let notes = store
        .list_notes_lite(None)
        .map_err(|e| anyhow::anyhow!(e))?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        // Never suggest the note the link is written in. A date-stamped log
        // linking to a date-stamped note matched itself on substring, so the
        // advice read "fix this broken link by linking to itself" (nw-100).
        let collision = if r.current_target_uid.is_empty() && r.candidate_count == 0 {
            normalization_collision_candidates(&r.wikilink_text, &r.source_uid, &notes)
        } else {
            Vec::new()
        };
        let (suggestions, suggested_total) = if collision.is_empty() {
            suggest_targets(&r.wikilink_text, &notes, max_suggestions, &r.source_uid)
        } else {
            let candidates = collision.iter().filter(|uid| uid.as_str() != r.source_uid);
            let total = candidates.clone().count();
            (candidates.take(max_suggestions).cloned().collect(), total)
        };
        // Computed before the literal moves `wikilink_text` out of `r`.
        let anchor = if r.current_target_uid.is_empty() && collision.is_empty() {
            missing_anchor(&r.wikilink_text, &notes)
        } else {
            None
        };
        out.push(BrokenLink {
            source_uid: r.source_uid,
            source_path: r.source_path,
            wikilink_text: r.wikilink_text,
            confidence: r.confidence,
            suggested_target_uids: suggestions,
            suggested_total,
            missing_anchor: anchor,
            resolved_target_uid: if r.current_target_uid.is_empty() {
                None
            } else {
                Some(r.current_target_uid)
            },
            candidate_count: if collision.is_empty() {
                r.candidate_count
            } else {
                collision.len()
            },
        });
    }
    Ok(out)
}

/// An unresolved target whose distinct on-disk spellings differ only by
/// Unicode normalization is a collision, not evidence that no note exists.
/// Limit this diagnostic to the source vault and actual filename identities;
/// never turn it into a resolved graph edge.
fn normalization_collision_candidates(
    target: &str,
    source_uid: &str,
    notes: &[NoteLite],
) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization;
    let Some(source) = notes.iter().find(|note| note.uid == source_uid) else {
        return Vec::new();
    };
    let target = target.split('#').next().unwrap_or("").trim();
    if target.is_empty() || std::path::Path::new(target).is_absolute() {
        return Vec::new();
    }
    let target_key = crate::index_md::wikilink_lookup_key(target);
    let target_key = target_key
        .strip_suffix(".md")
        .or_else(|| target_key.strip_suffix(".markdown"))
        .unwrap_or(&target_key);
    let qualified = target_key.contains('/');
    let source_folder = std::path::Path::new(&source.file_path)
        .parent()
        .and_then(|path| path.to_str())
        .unwrap_or("");
    let scoped_key = if source_folder.is_empty() {
        target_key.to_owned()
    } else {
        format!(
            "{}/{}",
            crate::index_md::wikilink_lookup_key(source_folder),
            target_key
        )
    };
    // Match the resolver's ordered exact-path tiers; do not union a
    // vault-relative match with a different source-relative path.
    let normalized = crate::index_md::normalize_relative(
        &crate::index_md::wikilink_lookup_key(source_folder),
        target_key,
    );
    let candidates: Vec<_> = notes
        .iter()
        .filter(|note| note.vault_uid == source.vault_uid)
        .filter_map(|note| {
            let stem = std::path::Path::new(&note.file_path)
                .file_stem()?
                .to_str()?;
            let key = crate::index_md::wikilink_lookup_key(&note.file_path);
            let key = key
                .strip_suffix(".md")
                .or_else(|| key.strip_suffix(".markdown"))
                .unwrap_or(&key)
                .to_owned();
            Some((note, stem, key))
        })
        .collect();
    let selected_path = if qualified {
        [
            Some(target_key),
            Some(scoped_key.as_str()),
            normalized.as_deref(),
        ]
        .into_iter()
        .flatten()
        .find(|key| candidates.iter().any(|(_, _, path)| path.as_str() == *key))
    } else {
        None
    };
    let mut original_spellings = HashMap::new();
    let mut has_normalization_variants = false;
    let mut uids = Vec::new();
    for (note, stem, path) in candidates {
        let matched = match selected_path {
            Some(selected) => path == selected,
            None if qualified => false,
            None => crate::index_md::wikilink_lookup_key(stem) == target_key,
        };
        if matched {
            uids.push(note.uid.clone());
            let spelling = if qualified {
                note.file_path
                    .rsplit_once('.')
                    .map_or(note.file_path.as_str(), |(path, _)| path)
            } else {
                stem
            };
            let normalized: String = spelling.nfc().collect();
            let original = original_spellings.entry(normalized).or_insert(spelling);
            has_normalization_variants |= *original != spelling;
        }
    }
    // Ordinary duplicate names still use the resolver's proximity rules.
    if !has_normalization_variants {
        return Vec::new();
    }
    uids.sort();
    uids.dedup();
    uids
}

/// The anchor of an unresolved `[[Note#anchor]]` link whose note part names
/// an existing note by filename stem, path or title (case-insensitive), so
/// the anchor alone is what failed to resolve.
fn missing_anchor(text: &str, notes: &[NoteLite]) -> Option<String> {
    let (note, anchor) = text.split_once('#')?;
    let note = note.trim().to_lowercase();
    let anchor = anchor.trim();
    if note.is_empty() || anchor.is_empty() {
        return None;
    }
    let note = note.strip_suffix(".md").unwrap_or(&note);
    notes
        .iter()
        .any(|candidate| {
            let path = candidate.file_path.replace('\\', "/").to_lowercase();
            let path = path.strip_suffix(".md").unwrap_or(&path);
            note_stem(&candidate.file_path) == note
                || candidate.title.to_lowercase() == note
                || path == note
                || path.ends_with(&format!("/{note}"))
        })
        .then(|| anchor.to_string())
}

/// Rank note UIDs by how well their title matches `text` (case-insensitive
/// substring either direction, with exact match first). Returns at most `max`.
/// Collapse a link target or note key to a comparable form: lowercase, with
/// every run of non-alphanumeric characters reduced to a single space.
///
/// Lets `blast-radius-production-grade` match a note whose stem is written
/// `Blast Radius Production Grade` without resorting to fuzzy distance.
fn normalize_key(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for ch in value.chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_space = true;
        }
    }
    out
}

/// The filename stem of a note's path, lowercased.
fn note_stem(file_path: &str) -> String {
    std::path::Path::new(file_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_lowercase()
}

/// Rank note UIDs by how well their TITLE or FILENAME STEM matches `text`.
///
/// Stems matter because Obsidian wikilinks target filenames, and the resolver
/// keys on stems too (its priority 3/3b). This function looked only at titles,
/// so it stayed silent on the one case where a suggestion is most valuable: a
/// target that matches a filename stem shared by SEVERAL notes. The resolver
/// requires a unique stem and so declines to pick, leaving the link unresolved —
/// and with no suggestion, the caller was told nothing at all despite both
/// candidates being known (nw-100).
///
/// Deliberately exact-or-substring, with no edit-distance fuzzing. On the real
/// vault most unresolved links point at targets that do not exist anywhere —
/// backlog IDs that are YAML entries rather than notes, and notes since deleted.
/// Fuzzy matching would manufacture a confident-looking suggestion for every one
/// of them, which is worse than returning none.
/// Returns `(the kept uids, how many matched before `max` cut)` — the same
/// shape `collect_tolerating_corrupt` uses for the same reason: a bare `Vec`
/// has nowhere to say what it declined, and `scored.len()` was computed on the
/// line above the `.take(max)` and dropped (nw-362(a)).
fn suggest_targets(
    text: &str,
    notes: &[NoteLite],
    max: usize,
    source_uid: &str,
) -> (Vec<String>, usize) {
    let needle = text.trim().to_lowercase();
    if needle.is_empty() {
        return (vec![], 0);
    }
    let needle_norm = normalize_key(&needle);

    let mut scored: Vec<(u8, &NoteLite)> = Vec::new();
    for n in notes {
        if n.uid == source_uid {
            continue;
        }
        let title = n.title.to_lowercase();
        let stem = note_stem(&n.file_path);

        // Exact on either key, raw or normalized.
        let exact = title == needle
            || stem == needle
            || (!needle_norm.is_empty()
                && (normalize_key(&title) == needle_norm || normalize_key(&stem) == needle_norm));

        let score = if exact {
            3
        } else if title.contains(&needle) || (!stem.is_empty() && stem.contains(&needle)) {
            2
        } else if (!title.is_empty() && needle.contains(&title))
            || (!stem.is_empty() && needle.contains(&stem))
        {
            1
        } else {
            0
        };
        if score > 0 {
            scored.push((score, n));
        }
    }
    // Deterministic order: score, then title, then uid — the uid tiebreak keeps
    // two notes sharing a stem AND a title from ordering arbitrarily.
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.title.cmp(&b.1.title))
            .then_with(|| a.1.uid.cmp(&b.1.uid))
    });
    let matched_total = scored.len();
    let kept: Vec<String> = scored
        .into_iter()
        .take(max)
        .map(|(_, n)| n.uid.clone())
        .collect();
    (kept, matched_total)
}

// ── 2. orphan documents ──────────────────────────────────────────────────────

/// A note with no inbound and no outbound wikilinks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OrphanDocument {
    pub uid: String,
    pub title: String,
    pub file_path: String,
}

/// Find notes with zero inbound AND zero outbound wikilinks, excluding any
/// note matching the allowlist. `path_prefix` (when set) restricts to notes
/// whose file path starts with it. `vault_uid` (when set) restricts to one
/// vault. `allowlist` defaults to [`DEFAULT_ORPHAN_ALLOWLIST`] when empty.
pub fn orphan_documents(
    store: &GraphStore,
    vault_uid: Option<&str>,
    path_prefix: Option<&str>,
    allowlist: &[String],
) -> Result<Vec<OrphanDocument>> {
    let notes = store
        .list_notes_lite(vault_uid)
        .map_err(|e| anyhow::anyhow!(e))?;
    if notes.is_empty() {
        return Ok(vec![]);
    }
    let with_out = store
        .note_uids_with_outbound_wikilinks()
        .map_err(|e| anyhow::anyhow!(e))?;
    let with_in = store
        .note_uids_with_inbound_wikilinks()
        .map_err(|e| anyhow::anyhow!(e))?;

    let default_allow: Vec<String>;
    let allow: &[String] = if allowlist.is_empty() {
        default_allow = DEFAULT_ORPHAN_ALLOWLIST
            .iter()
            .map(|s| s.to_string())
            .collect();
        &default_allow
    } else {
        allowlist
    };

    let mut out = Vec::new();
    for n in notes {
        if with_out.contains(&n.uid) || with_in.contains(&n.uid) {
            continue;
        }
        if let Some(prefix) = path_prefix
            && !n.file_path.starts_with(prefix)
        {
            continue;
        }
        if is_allowlisted(&n, allow) {
            continue;
        }
        out.push(OrphanDocument {
            uid: n.uid,
            title: n.title,
            file_path: n.file_path,
        });
    }
    out.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    Ok(out)
}

/// True when a note matches an allowlist entry. An entry that looks like a
/// path/filename (contains `.` or `/`) matches case-insensitively as a suffix
/// of the file path or an exact title match; a bare token (e.g. "MOC") matches
/// as a substring of the path or title.
fn is_allowlisted(note: &NoteLite, allowlist: &[String]) -> bool {
    let path_lc = note.file_path.to_lowercase().replace('\\', "/");
    let title_lc = note.title.to_lowercase();
    for entry in allowlist {
        let e = entry.to_lowercase().replace('\\', "/");
        if e.is_empty() {
            continue;
        }
        if e.contains('.') || e.contains('/') {
            if path_lc == e || path_lc.ends_with(&format!("/{e}")) || title_lc == e {
                return true;
            }
        } else if path_lc.contains(&e) || title_lc.contains(&e) {
            return true;
        }
    }
    false
}

// ── 3. topic clusters ────────────────────────────────────────────────────────

/// A community of notes connected by wikilinks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicCluster {
    pub cluster_id: u32,
    pub members: Vec<String>,
    pub label: String,
}

/// Run Louvain-style local-moving community detection over the Note↔Note
/// wikilink subgraph and return one cluster per detected community. The label
/// is the title of the highest-PageRank member (falling back to highest
/// wikilink-degree, then the first member). Reuses the SAME
/// [`clustering::leiden`] algorithm the code graph uses (single-level local
/// moving, not full Leiden) — only the loader differs. Empty DB → empty vec.
pub fn topic_clusters(store: &GraphStore, resolution: f64) -> Result<Vec<TopicCluster>> {
    let notes = store
        .list_notes_lite(None)
        .map_err(|e| anyhow::anyhow!(e))?;
    if notes.is_empty() {
        return Ok(vec![]);
    }
    let edges = store
        .note_wikilink_edges()
        .map_err(|e| anyhow::anyhow!(e))?;

    Ok(topic_clusters_from(&notes, &edges, resolution))
}

/// Pure core of [`topic_clusters`]: cluster `notes` joined by `edges`
/// (source uid, target uid). Split out so a test can feed the same content in
/// different orders.
fn topic_clusters_from(
    notes: &[NoteLite],
    edges: &[(String, String)],
    resolution: f64,
) -> Vec<TopicCluster> {
    // nw-958: nodes in uid order, parallel links folded into one weighted
    // pair (weight = number of links), so store row order cannot reach Leiden.
    let uids: Vec<&str> = notes.iter().map(|n| n.uid.as_str()).collect();
    let canon = clustering::canonical_graph(
        &uids,
        edges.iter().map(|(s, d)| (s.as_str(), d.as_str(), 1.0)),
    );
    let sorted: Vec<&NoteLite> = canon.order.iter().map(|&i| &notes[i]).collect();
    let degree: Vec<usize> = canon
        .graph
        .neighbors
        .iter()
        .map(|list| list.iter().map(|(_, w)| w.round() as usize).sum())
        .collect();
    let result = clustering::leiden(&canon.graph, resolution, 100);

    // `leiden` numbers communities (size desc, lowest member index asc), and
    // indices are uid-ordered, so ids and member lists are content-derived.
    let mut clusters: Vec<TopicCluster> = Vec::new();
    for community in &result.communities {
        if community.members.is_empty() {
            continue;
        }
        let label = label_for(&community.members, &sorted, &degree);
        let members: Vec<String> = community
            .members
            .iter()
            .map(|&idx| sorted[idx].uid.clone())
            .collect();
        clusters.push(TopicCluster {
            cluster_id: community.id,
            members,
            label,
        });
    }
    clusters.sort_by(|a, b| {
        b.members
            .len()
            .cmp(&a.members.len())
            .then_with(|| a.cluster_id.cmp(&b.cluster_id))
    });
    clusters
}

/// Pick a label for a cluster: title of the highest-PageRank member, breaking
/// ties (e.g. PageRank all zero) by wikilink degree, then by lowest uid.
///
/// nw-958: PageRank scores come from a power iteration that follows store edge
/// order, so mathematically equal scores can differ in the last bit between
/// two stores. Scores within a relative 1e-9 of the best finite score count as
/// tied, so such noise cannot flip the label.
fn label_for(member_idxs: &[usize], notes: &[&NoteLite], degree: &[usize]) -> String {
    const REL_TOLERANCE: f64 = 1e-9;
    let best = member_idxs
        .iter()
        .map(|&i| notes[i].pagerank_score)
        .filter(|s| s.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let threshold = if best.is_finite() {
        best - REL_TOLERANCE * best.abs()
    } else {
        f64::NEG_INFINITY
    };
    member_idxs
        .iter()
        .filter(|&&i| {
            let s = notes[i].pagerank_score;
            // With no finite score at all, every member stays a candidate.
            !best.is_finite() || (s.is_finite() && s >= threshold)
        })
        .max_by(|&&a, &&b| {
            degree[a]
                .cmp(&degree[b])
                .then_with(|| notes[b].uid.cmp(&notes[a].uid))
        })
        .map(|&idx| notes[idx].title.clone())
        .unwrap_or_default()
}

// ── 4. tag graph ─────────────────────────────────────────────────────────────

/// Co-occurring tag with the number of notes it shares with the focus tag.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoOccurringTag {
    pub tag: String,
    pub count: usize,
}

/// Tag co-occurrence result for a single focus tag.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagGraph {
    pub tag: String,
    /// Notes carrying this tag OR any nested descendant of it.
    pub count: usize,
    /// The descendant tags folded into `count`, e.g. `project/nestweaver` for
    /// a focus of `project`. Empty for a leaf.
    ///
    /// nw-172: emitted so a caller can tell "47 notes, 46 of them from
    /// children" from "47 notes on this exact tag" — the count alone cannot
    /// express that, and the previous bare `0` for a parent tag was
    /// indistinguishable from "no such tag".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub descendants: Vec<String>,
    /// Notes carrying this tag EXACTLY, excluding descendants.
    #[serde(default)]
    pub exact_count: usize,
    pub co_occurring: Vec<CoOccurringTag>,
}

/// Compute the focus `tag`'s note count and its co-occurring tags (tags that
/// appear on the same notes), ranked by shared-note count descending. Empty DB
/// or unknown tag → `{tag, count: 0, co_occurring: []}`.
pub fn tag_graph(store: &GraphStore, tag: &str) -> Result<TagGraph> {
    let focus = tag.trim().trim_start_matches('#').to_lowercase();
    let sets = store.note_tag_sets().map_err(|e| anyhow::anyhow!(e))?;
    Ok(tag_graph_from_sets(&focus, &sets))
}

/// Bounded MCP population and selection, leaving complete CLI analysis intact.
/// Counts become lower bounds when membership work stops early.
pub fn tag_graph_bounded(
    store: &GraphStore,
    focus: Option<&str>,
    limit: usize,
) -> Result<serde_json::Value> {
    use serde_json::json;
    let normalized_focus = focus.map(|value| value.trim().trim_start_matches('#').to_lowercase());
    if normalized_focus.is_none() {
        match store.all_focus_tag_counts(500, limit.min(32), 20_000) {
            Ok((counts, co_tags, population_cut, co_tag_cut)) => {
                return tag_graph_all_bounded(counts, co_tags, population_cut, co_tag_cut, limit);
            }
            Err(error) => {
                GraphStore::check_read_deadline()?;
                tracing::warn!(%error, "all-tag aggregation unavailable; using bounded membership read");
            }
        }
    }
    let aggregate = if let Some(focus) = normalized_focus.as_deref() {
        match store.focus_tag_counts(focus, 2000) {
            Ok((count, exact_count, rows, cut)) => {
                let prefix = format!("{focus}/");
                let mut descendants = Vec::new();
                let mut co_occurring = Vec::new();
                for (tag, count) in rows {
                    let normalized = tag.to_lowercase();
                    if normalized == focus {
                        continue;
                    }
                    if normalized.starts_with(&prefix) {
                        descendants.push(tag);
                    } else {
                        co_occurring.push(CoOccurringTag { tag, count });
                    }
                }
                descendants.sort();
                co_occurring.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
                Some((
                    TagGraph {
                        tag: focus.to_string(),
                        count,
                        descendants,
                        exact_count,
                        co_occurring,
                    },
                    cut,
                ))
            }
            Err(error) => {
                // Preserve the existing bounded path when a store cannot run
                // the aggregation; a deadline must still stop the request.
                GraphStore::check_read_deadline()?;
                tracing::warn!(%error, "tag aggregation unavailable; using bounded membership read");
                None
            }
        }
    } else {
        None
    };
    let (sets, work_cut) = match &aggregate {
        Some((_, cut)) => (Vec::new(), *cut),
        None => store.note_tag_sets_bounded(2000)?,
    };
    let render = |focus: &str| {
        let mut graph = aggregate
            .as_ref()
            .filter(|(graph, _)| graph.tag == focus)
            .map(|(graph, _)| graph.clone())
            .unwrap_or_else(|| tag_graph_from_sets(focus, &sets));
        let neighbors_total = graph.co_occurring.len();
        let descendants_total = graph.descendants.len();
        let mut bytes = 3000usize;
        graph.co_occurring.truncate(limit);
        let mut admitted = 0;
        for neighbor in &graph.co_occurring {
            let cost = serde_json::to_vec(neighbor)
                .expect("co-occurrence serialization")
                .len()
                .saturating_add(1)
                .saturating_add(
                    neighbor
                        .tag
                        .chars()
                        .filter(|c| matches!(c, '\u{2028}' | '\u{2029}'))
                        .count()
                        * 3,
                );
            if cost > bytes {
                break;
            }
            bytes -= cost;
            admitted += 1;
        }
        graph.co_occurring.truncate(admitted);
        graph.descendants.truncate(limit);
        let mut admitted = 0;
        for tag in &graph.descendants {
            let cost = serde_json::to_vec(tag)
                .expect("descendant serialization")
                .len()
                .saturating_add(1)
                .saturating_add(
                    tag.chars()
                        .filter(|c| matches!(c, '\u{2028}' | '\u{2029}'))
                        .count()
                        * 3,
                );
            if cost > bytes {
                break;
            }
            bytes -= cost;
            admitted += 1;
        }
        graph.descendants.truncate(admitted);
        let returned_neighbors = graph.co_occurring.len();
        let returned_descendants = graph.descendants.len();
        let mut value = serde_json::to_value(graph).expect("tag graph serialization");
        value["co_occurring_total"] = json!(neighbors_total);
        value["descendants_total"] = json!(descendants_total);
        value["truncated"] = json!(
            work_cut
                || neighbors_total > returned_neighbors
                || descendants_total > returned_descendants
        );
        value["count_relation"] = json!(if work_cut { "gte" } else { "eq" });
        value["population_complete"] = json!(!work_cut);
        value
    };
    if let Some(focus) = focus {
        let mut value = render(&focus.trim().trim_start_matches('#').to_lowercase());
        if work_cut {
            value["retry_guidance"] = json!(
                "Tag membership work stopped; counts are lower bounds. Use `nestweaver brain tag-graph` for complete counts."
            );
        }
        return Ok(value);
    }
    // Rank lightweight counts before building any neighbor graphs. Include
    // descendant notes in each tag's count, matching the complete analysis.
    let distinct: std::collections::BTreeSet<String> = sets
        .iter()
        .flat_map(|(_, tags)| {
            tags.iter()
                .map(|t| t.trim().trim_start_matches('#').to_lowercase())
        })
        .filter(|t| !t.is_empty())
        .collect();
    let mut ranked: Vec<_> = distinct
        .iter()
        .map(|tag| {
            let prefix = format!("{tag}/");
            let count = sets
                .iter()
                .filter(|(_, tags)| {
                    tags.iter()
                        .any(|t| t.to_lowercase() == *tag || t.to_lowercase().starts_with(&prefix))
                })
                .count();
            (tag, count)
        })
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut tags = Vec::new();
    let mut remaining = 14_000usize;
    for (tag, _) in ranked.iter().take(limit) {
        let graph = render(tag);
        let cost = serde_json::to_vec(&graph)?.len().saturating_mul(2);
        if cost > remaining {
            break;
        }
        remaining -= cost;
        tags.push(graph);
    }
    Ok(
        json!({"total":ranked.len(),"returned":tags.len(),"truncated":work_cut || ranked.len()>tags.len() || tags.iter().any(|tag|tag["truncated"]==true),"total_relation":if work_cut {"gte"} else {"eq"},"population_complete":!work_cut,"tags":tags,"retry_guidance":if work_cut {Some("Tag membership work stopped; totals and counts are lower bounds. Use `nestweaver brain tag-graph` for complete counts.")} else {None}}),
    )
}

/// Build the bounded all-tags response from database-aggregated exact focus
/// counts. Co-occurrence details are fetched only for selected tags, capped at
/// 32 focus queries and by the existing response byte budget.
fn tag_graph_all_bounded(
    mut counts: Vec<(String, usize, usize)>,
    co_tags: Vec<(String, String, usize)>,
    population_cut: bool,
    co_tag_cut: bool,
    limit: usize,
) -> Result<serde_json::Value> {
    use serde_json::json;

    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let total = counts.len();
    let selection_limit = limit.min(32);
    let mut co_tags_by_focus: HashMap<String, Vec<CoOccurringTag>> = HashMap::new();
    for (focus, tag, count) in co_tags {
        co_tags_by_focus
            .entry(focus)
            .or_default()
            .push(CoOccurringTag { tag, count });
    }
    let mut tags = Vec::new();
    let mut remaining_bytes = 14_000usize;
    let mut graph_cut = false;
    for (focus, count, exact_count) in counts.iter().take(selection_limit) {
        let prefix = format!("{focus}/");
        let mut descendants = Vec::new();
        let mut co_occurring = Vec::new();
        for row in co_tags_by_focus.remove(focus).unwrap_or_default() {
            let tag = row.tag;
            let normalized = tag.to_lowercase();
            if normalized == *focus {
                continue;
            }
            if normalized.starts_with(&prefix) {
                descendants.push(tag);
            } else {
                co_occurring.push(CoOccurringTag {
                    tag,
                    count: row.count,
                });
            }
        }
        descendants.sort();
        co_occurring.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
        let neighbors_total = co_occurring.len();
        let descendants_total = descendants.len();
        co_occurring.truncate(limit);
        descendants.truncate(limit);
        let graph = TagGraph {
            tag: focus.clone(),
            count: *count,
            descendants,
            exact_count: *exact_count,
            co_occurring,
        };
        let mut value = serde_json::to_value(graph)?;
        value["co_occurring_total"] = json!(neighbors_total);
        value["descendants_total"] = json!(descendants_total);
        value["co_occurring_total_relation"] = json!(if co_tag_cut { "gte" } else { "eq" });
        value["truncated"] = json!(
            co_tag_cut
                || neighbors_total > value["co_occurring"].as_array().map_or(0, Vec::len)
                || descendants_total > value["descendants"].as_array().map_or(0, Vec::len)
        );
        graph_cut |= co_tag_cut;
        let cost = serde_json::to_vec(&value)?.len().saturating_mul(2);
        if cost > remaining_bytes {
            break;
        }
        remaining_bytes -= cost;
        tags.push(value);
    }
    let truncated = population_cut
        || graph_cut
        || total > tags.len()
        || counts.len() > selection_limit
        || tags.iter().any(|tag| tag["truncated"] == true);
    Ok(json!({
        "total": total,
        "returned": tags.len(),
        "truncated": truncated,
        "total_relation": if population_cut { "gte" } else { "eq" },
        "population_complete": !population_cut,
        "tags": tags,
        "retry_guidance": if population_cut || graph_cut {
            Some("Tag aggregation reached its distinct-tag or co-tag bound; use `nestweaver brain tag-graph <tag>` for a focused exact result.")
        } else { None },
    }))
}

/// Build a [`TagGraph`] for every distinct tag in the vault, sorted by note
/// count descending then tag name ascending. This is the full tag
/// co-occurrence graph in one call, intended for taxonomy-drift detection.
/// Empty DB / no tags → empty vec.
pub fn tag_graph_all(store: &GraphStore) -> Result<Vec<TagGraph>> {
    let sets = store.note_tag_sets().map_err(|e| anyhow::anyhow!(e))?;

    // Collect the distinct (normalized) tags across all notes.
    let mut distinct: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (_note, tags) in &sets {
        for t in tags {
            let norm = t.trim().trim_start_matches('#').to_lowercase();
            if !norm.is_empty() && seen.insert(norm.clone()) {
                distinct.push(norm);
            }
        }
    }

    let mut graphs: Vec<TagGraph> = distinct
        .iter()
        .map(|focus| tag_graph_from_sets(focus, &sets))
        .collect();
    graphs.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
    Ok(graphs)
}

/// Shared co-occurrence computation for a single normalized focus tag against
/// pre-fetched note tag sets. `focus` must already be trimmed/lowercased.
fn tag_graph_from_sets(focus: &str, sets: &[(String, Vec<String>)]) -> TagGraph {
    // nw-172: a parent tag matches its nested descendants.
    //
    // `#project` used to match only the literal tag `project` and returned 0
    // while `project/nestweaver` returned 46 — a silent zero for a tag that
    // demonstrably exists in the hierarchy, indistinguishable from "no such
    // tag". Obsidian's own search matches descendants for a parent, which is
    // the behaviour a vault user arrives with.
    //
    // The separator is required: `project` matches `project/x` but never
    // `projects`, which a bare prefix test would silently fold in.
    let prefix = format!("{focus}/");
    let matches_focus = |t: &str| {
        let lower = t.to_lowercase();
        lower == focus || lower.starts_with(&prefix)
    };

    let mut focus_count = 0usize;
    let mut exact_count = 0usize;
    let mut descendants: Vec<String> = Vec::new();
    let mut seen_descendant = std::collections::HashSet::new();
    let mut co: HashMap<String, usize> = HashMap::new();
    for (_note, tags) in sets {
        if !tags.iter().any(|t| matches_focus(t)) {
            continue;
        }
        focus_count += 1;
        if tags.iter().any(|t| t.to_lowercase() == focus) {
            exact_count += 1;
        }
        for t in tags {
            if matches_focus(t) {
                // A descendant is part of the focus, not a co-occurrence —
                // counting `project/nestweaver` as co-occurring with `project`
                // would report the hierarchy as a relationship.
                if t.to_lowercase() != focus && seen_descendant.insert(t.to_lowercase()) {
                    descendants.push(t.clone());
                }
                continue;
            }
            *co.entry(t.clone()).or_default() += 1;
        }
    }
    descendants.sort();
    let mut co_occurring: Vec<CoOccurringTag> = co
        .into_iter()
        .map(|(tag, count)| CoOccurringTag { tag, count })
        .collect();
    co_occurring.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));

    TagGraph {
        tag: focus.to_string(),
        count: focus_count,
        descendants,
        exact_count,
        co_occurring,
    }
}

// ── 5. doc stats ─────────────────────────────────────────────────────────────

/// A tag with its note count, for the top-tags summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagCount {
    pub tag: String,
    pub count: usize,
}

/// Aggregate statistics over the document graph. Every key is always present
/// (empty DB → zeros / empty collections).
///
/// nw-345: the link counts do not agree with each other and are not meant to —
/// each names the population it counts. See
/// [`crate::index_md::MarkdownIndexResult`] for the full set and why a
/// de-duplication introduced to make a LIST readable is not a definition of a
/// METRIC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocStats {
    pub total_notes: usize,
    /// nw-345: one per WIKILINK_TO_NOTE / WIKILINK_TO_HEADING EDGE, so a single
    /// ambiguous link contributes N. It was printed as `total wikilinks:` one
    /// line above a numerator that counts neither edges nor occurrences — a
    /// denominator that matched nothing on the same screen.
    pub wikilink_edges: usize,
    /// Links that point at no note at all, deduped to distinct (source note,
    /// target text). This is the vault-health number, and it is a strictly
    /// smaller population than the indexer's occurrence count — see
    /// [`crate::index_md::MarkdownIndexResult`] for all five.
    pub unresolved_link_targets: usize,
    /// The same links deduped only to (source section, target text) — the
    /// granularity the graph actually stores. Reported so the step between the
    /// indexer's occurrence count and `unresolved_link_targets` is visible
    /// rather than left as an unexplained gap (nw-345).
    ///
    /// OCCURRENCES are deliberately absent: the graph does not record them, and
    /// inventing a proxy for them here would recreate exactly the defect this
    /// field exists to close. `brain add` reports them.
    pub unresolved_link_section_targets: usize,
    /// Links that name several notes (ambiguous). Broken, like unresolved
    /// ones. Same (source note, target text) dedup. `#[serde(default)]` for
    /// a reply from a daemon older than this field.
    #[serde(default)]
    pub ambiguous_link_targets: usize,
    /// Links that resolved to ONE note, but below full confidence — a
    /// proximity-narrowed, path-basename or alias match rather than an exact
    /// path or exact unique name. Not broken. Counted separately because
    /// folding them into the unresolved count reported 75% of a healthy vault
    /// as broken when the real figure was 11%. Same (source note,
    /// target text) dedup.
    pub low_confidence_link_targets: usize,
    pub orphans: usize,
    pub avg_outdegree: f64,
    pub top_tags: Vec<TagCount>,
    pub notes_by_year: HashMap<String, usize>,
}

/// Compose the other document-graph functions plus counts into a single
/// summary. `top_tags` is capped at `top_tags_limit`. Graceful on empty DB.
pub fn doc_stats(store: &GraphStore, top_tags_limit: usize) -> Result<DocStats> {
    let total_notes = store.count_notes().map_err(|e| anyhow::anyhow!(e))?;
    let wikilink_edges = store
        .count_wikilink_edges()
        .map_err(|e| anyhow::anyhow!(e))?;
    let unresolved_link_section_targets = store
        .count_unresolved_wikilink_nodes()
        .map_err(|e| anyhow::anyhow!(e))?;
    let (broken_links, low_confidence_links) = split_broken_links(broken_links(store, 0)?);
    let broken = broken_links.iter().filter(|l| l.is_unresolved()).count();
    let ambiguous = broken_links.len() - broken;
    let low_confidence = low_confidence_links.len();
    let orphans = orphan_documents(store, None, None, &[])?.len();

    // avg_outdegree: note-level wikilink edges / total notes.
    let note_edges = store
        .note_wikilink_edges()
        .map_err(|e| anyhow::anyhow!(e))?;
    let avg_outdegree = if total_notes == 0 {
        0.0
    } else {
        note_edges.len() as f64 / total_notes as f64
    };

    // top_tags from note tag sets.
    let sets = store.note_tag_sets().map_err(|e| anyhow::anyhow!(e))?;
    let mut tag_counts: HashMap<String, usize> = HashMap::new();
    for (_note, tags) in &sets {
        for t in tags {
            *tag_counts.entry(t.clone()).or_default() += 1;
        }
    }
    let mut top_tags: Vec<TagCount> = tag_counts
        .into_iter()
        .map(|(tag, count)| TagCount { tag, count })
        .collect();
    top_tags.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
    top_tags.truncate(top_tags_limit);

    // notes_by_year from created_at (fallback modified_at) ISO timestamps.
    let mut notes_by_year: HashMap<String, usize> = HashMap::new();
    for note in store.list_notes(None).map_err(|e| anyhow::anyhow!(e))? {
        let ts = note.created_at.as_deref().or(note.modified_at.as_deref());
        if let Some(year) = ts.and_then(|t| t.get(0..4)).filter(|y| y.len() == 4) {
            *notes_by_year.entry(year.to_string()).or_default() += 1;
        }
    }

    Ok(DocStats {
        total_notes,
        wikilink_edges,
        unresolved_link_targets: broken,
        unresolved_link_section_targets,
        ambiguous_link_targets: ambiguous,
        low_confidence_link_targets: low_confidence,
        orphans,
        avg_outdegree,
        top_tags,
        notes_by_year,
    })
}

// ── tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index_md::index_markdown_directory_in_memory;
    use std::collections::HashSet as Set;
    use std::fs;

    fn make_vault(files: &[(&str, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("vault");
        fs::create_dir_all(&root).unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&path, content).unwrap();
        }
        (dir, root)
    }

    /// A vault exercising every F9 surface:
    /// - Alpha + Beta link to each other (resolved, high confidence).
    /// - Two notes both titled "Dup"; a link to "Dup" is ambiguous → conf < 1.0
    ///   (a broken/suspect link).
    /// - Island.md links to nothing and nothing links to it → orphan.
    /// - index.md is an allowlisted island → NOT an orphan.
    /// - Alpha + Beta share the #project tag; Beta also has #urgent → tag
    ///   co-occurrence.
    fn f9_vault() -> (tempfile::TempDir, GraphStore) {
        let (dir, root) = make_vault(&[
            (
                "Alpha.md",
                "---\ntags: [project]\n---\n# Alpha\n\nSee [[Beta]] and [[Dup]].\n",
            ),
            (
                "Beta.md",
                "---\ntags: [project, urgent]\n---\n# Beta\n\nBack to [[Alpha]].\n",
            ),
            ("one/Dup.md", "# Dup\n\nfirst dup\n"),
            ("two/Dup.md", "# Dup\n\nsecond dup\n"),
            ("Island.md", "# Island\n\nNo links here.\n"),
            ("index.md", "# Index\n\nA lonely MOC.\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        (dir, store)
    }

    #[test]
    fn broken_links_surfaces_ambiguous_wikilink() {
        let (_dir, store) = f9_vault();
        let broken = broken_links(&store, 5).unwrap();
        // The [[Dup]] link from Alpha is ambiguous (two notes titled "Dup"),
        // so its edges carry confidence < 1.0 and surface as broken.
        assert!(
            !broken.is_empty(),
            "expected at least one broken/ambiguous wikilink, got none"
        );
        let dup = broken
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("Dup"))
            .expect("a broken link for [[Dup]]");
        assert!(dup.confidence < 1.0);
        // Suggestions should include at least one of the two Dup notes.
        assert!(
            !dup.suggested_target_uids.is_empty(),
            "expected suggested targets for [[Dup]]"
        );
    }

    /// nw-297: genuinely-broken links must sort BEFORE lower-tier resolutions.
    /// `broken_wikilinks` emits the `WHERE r.confidence < 1.0` block first and
    /// the `UnresolvedWikilink` block second, preserving insertion order — so on
    /// the real vault all 226 real breakages sort after all 1102 benign ones and
    /// the default `--limit 50` page contains zero of them.
    #[test]
    fn genuinely_broken_links_sort_before_lower_tier_resolutions() {
        let (_dir, root) = make_vault(&[
            (
                "folder/a.md",
                "# A\n\nSee [[Sibling]], [[Second]], [[Third]] and [[Nowhere At All]].\n",
            ),
            ("folder/Sibling.md", "# Different Title Entirely\n"),
            ("folder/Second.md", "# Another Title\n"),
            ("folder/Third.md", "# Yet Another Title\n"),
            // Same stems elsewhere, so the sibling links are proximity-narrowed
            // lower-tier resolutions rather than exact unique matches.
            ("other/Sibling.md", "# Elsewhere One\n"),
            ("other/Second.md", "# Elsewhere Two\n"),
            ("other/Third.md", "# Elsewhere Three\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let links = broken_links(&store, 0).unwrap();
        let first_broken = links.iter().position(|l| l.is_unresolved());
        let first_resolved = links.iter().position(|l| !l.is_unresolved());
        assert!(
            first_broken.is_some(),
            "precondition: one dangling link exists"
        );
        assert!(
            first_resolved.is_some(),
            "precondition: lower-tier resolutions exist"
        );
        assert!(
            first_broken < first_resolved,
            "nw-297: an unresolved link must not sort after ANY resolved one — \
             genuinely broken at index {first_broken:?}, first resolved at \
             {first_resolved:?}. This ordering is what makes the default \
             `broken-links` page report '0 genuinely broken' on a vault with 226."
        );

        // The default page must never claim zero when the total is nonzero.
        const DEFAULT_LIMIT: usize = 50;
        let page: Vec<_> = links.iter().take(DEFAULT_LIMIT).collect();
        let total_broken = links.iter().filter(|l| l.is_unresolved()).count();
        let page_broken = page.iter().filter(|l| l.is_unresolved()).count();
        assert!(
            total_broken == 0 || page_broken > 0,
            "the first page must surface at least one genuinely broken link when any exist"
        );
    }

    /// nw-297, the secondary key: within the unresolved block and within the
    /// resolved block, rows must be ordered by ASCENDING confidence so the page
    /// is a severity ranking rather than an arbitrary slice.
    #[test]
    fn broken_links_are_ordered_by_ascending_confidence() {
        let (_dir, store) = f9_vault();
        let links = broken_links(&store, 0).unwrap();
        let confidences: Vec<f32> = links.iter().map(|l| l.confidence).collect();
        let mut sorted = confidences.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        assert_eq!(
            confidences, sorted,
            "broken_wikilinks must return rows in ascending-confidence order"
        );
    }

    /// nw-100: a link that resolved at a lower tier is NOT broken.
    ///
    /// `[[Sibling]]` in `folder/a.md` resolves to `folder/Sibling.md` by
    /// same-folder match at confidence 0.95 — `other/Sibling.md` shares the
    /// stem, so proximity picked ONE target. It must carry a
    /// `resolved_target_uid`, and `doc_stats` must not count it as broken.
    #[test]
    fn a_lower_tier_resolution_is_not_broken() {
        let (_dir, root) = make_vault(&[
            (
                "folder/a.md",
                "# A\n\nSee [[Sibling]] and [[Nowhere At All]].\n",
            ),
            ("folder/Sibling.md", "# Different Title Entirely\n\nhi\n"),
            ("other/Sibling.md", "# Another Sibling\n\nhi\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let links = broken_links(&store, 5).unwrap();

        let sibling = links
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("Sibling"))
            .expect("[[Sibling]] should appear as a sub-1.0 resolution");
        assert!(
            sibling.confidence < 1.0,
            "same-folder match scores below 1.0"
        );
        assert!(
            !sibling.is_unresolved(),
            "it resolved — it must carry a target, not read as broken: {sibling:?}"
        );
        assert!(sibling.resolved_target_uid.is_some());

        let nowhere = links
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("Nowhere At All"))
            .expect("the dangling link should appear");
        assert!(
            nowhere.is_unresolved(),
            "a link to nothing is the only genuinely broken case"
        );

        // The headline metric must count only the dangling one.
        let stats = doc_stats(&store, 5).unwrap();
        assert_eq!(
            stats.unresolved_link_targets, 1,
            "only [[Nowhere At All]] is broken; counting the resolved one is the nw-100 defect"
        );
        assert!(
            stats.low_confidence_link_targets >= 1,
            "the lower-tier resolution must still be reported, just not as broken"
        );
    }

    fn note_lite(uid: &str, title: &str, file_path: &str) -> NoteLite {
        NoteLite {
            uid: uid.to_string(),
            title: title.to_string(),
            file_path: file_path.to_string(),
            vault_uid: "vault:test".to_string(),
            pagerank_score: 0.0,
        }
    }

    /// nw-100: the case where a suggestion is worth most.
    ///
    /// Two notes share the filename stem `blast-radius-production-grade`, so the
    /// resolver's stem tier requires uniqueness and declines to pick — the link
    /// is correctly unresolved. But both candidates are known, and the
    /// title-only suggester returned NOTHING because neither title resembles the
    /// stem. A human could disambiguate instantly if shown them.
    #[test]
    fn suggests_both_notes_that_share_a_filename_stem() {
        let notes = vec![
            note_lite(
                "note:backlog",
                "Blast Radius → production-grade for enterprise code review",
                "Workspaces/NestWeaver/backlog/blast-radius-production-grade.md",
            ),
            note_lite(
                "note:prd",
                "Blast Radius → Production-Grade — PRD",
                "Workspaces/NestWeaver/notes/2026-07/prd/blast-radius-production-grade.md",
            ),
            note_lite("note:other", "Unrelated", "misc/unrelated.md"),
        ];

        let (got, _) = suggest_targets("blast-radius-production-grade", &notes, 5, "note:src");

        assert!(got.contains(&"note:backlog".to_string()), "got: {got:?}");
        assert!(got.contains(&"note:prd".to_string()), "got: {got:?}");
        assert!(
            !got.contains(&"note:other".to_string()),
            "must not drag in unrelated notes: {got:?}"
        );
    }

    /// Separator style must not matter: a hyphenated target should match a note
    /// whose stem uses spaces, and vice versa.
    #[test]
    fn suggestion_matching_ignores_separator_style() {
        let notes = vec![note_lite(
            "note:a",
            "Some Other Title",
            "notes/Phase B Execution Index.md",
        )];
        let (got, _) = suggest_targets("phase-b-execution-index", &notes, 5, "note:src");
        assert_eq!(got, vec!["note:a".to_string()], "got: {got:?}");
    }

    /// The restraint matters as much as the recall. Most unresolved links on the
    /// real vault point at targets that exist NOWHERE — backlog IDs that are YAML
    /// entries rather than notes, and notes since deleted. Returning a
    /// confident-looking guess for those is worse than returning none, so there
    /// is deliberately no edit-distance fuzzing.
    #[test]
    fn a_target_that_exists_nowhere_gets_no_suggestion() {
        let notes = vec![
            note_lite(
                "note:a",
                "Daemon Architecture",
                "notes/daemon-architecture.md",
            ),
            note_lite("note:b", "Release Process", "notes/release-process.md"),
        ];
        for absent in ["nw-092", "server-mode-phase1-transport", "zzz"] {
            let (got, _) = suggest_targets(absent, &notes, 5, "note:src");
            assert!(
                got.is_empty(),
                "{absent:?} exists nowhere — a guess is worse than nothing, got: {got:?}"
            );
        }
    }

    /// nw-362(a). `max_suggestions` cuts INSIDE a row and the row could not
    /// say so, so a row cut at N was byte-identical to a row that genuinely
    /// had N. `scored.len()` — the pre-cap population — was computed on the
    /// line above the `.take(max)` and dropped.
    ///
    /// COUNTERWEIGHT: a row whose matches all fit must report
    /// `suggested_total == suggested_target_uids.len()`, or a fix that
    /// reports the population unconditionally passes.
    #[test]
    fn a_row_whose_suggestions_were_cut_says_how_many_matched() {
        // Three notes whose titles all contain the link text, so all three
        // score and the cap is the only thing that can reduce them.
        let notes = vec![
            note_lite("note:a", "Daemon Architecture Alpha", "notes/a.md"),
            note_lite("note:b", "Daemon Architecture Beta", "notes/b.md"),
            note_lite("note:c", "Daemon Architecture Gamma", "notes/c.md"),
        ];

        let (cut, cut_total) = suggest_targets("Daemon Architecture", &notes, 1, "note:src");
        assert_eq!(cut.len(), 1, "the cap must bite: {cut:?}");
        assert_eq!(
            cut_total, 3,
            "the row cannot distinguish `cut at 1` from `only one note matched`, so a \
             reviewer cannot tell whether raising --max-suggestions would help"
        );

        // COUNTERWEIGHT: nothing cut, nothing claimed.
        let (whole, whole_total) = suggest_targets("Daemon Architecture", &notes, 50, "note:src");
        assert_eq!(whole.len(), 3);
        assert_eq!(
            whole_total,
            whole.len(),
            "an uncut row must report its own length, or the field is unfalsifiable"
        );
    }

    /// nw-362(a), end to end: the count has to reach the ROW, because the row
    /// is what every route serialises. `BrokenLink` is `Serialize`, so proving
    /// it here proves it for `brain broken-links --json`, the human renderer
    /// and `brain_broken_links` over MCP at once.
    #[test]
    fn a_broken_link_row_carries_its_suggestion_population() {
        let (_dir, root) = make_vault(&[
            ("src.md", "# Src\n\nSee [[Daemon Architecture]].\n"),
            ("a.md", "# Daemon Architecture Alpha\n\nhi\n"),
            ("b.md", "# Daemon Architecture Beta\n\nhi\n"),
            ("c.md", "# Daemon Architecture Gamma\n\nhi\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let cut = broken_links(&store, 1).unwrap();
        let row = cut
            .iter()
            .find(|l| l.wikilink_text.eq_ignore_ascii_case("Daemon Architecture"))
            .expect("the dangling link must be reported");
        assert_eq!(
            row.suggested_target_uids.len(),
            1,
            "the cap must bite: {row:?}"
        );
        assert!(
            row.suggested_total > row.suggested_target_uids.len(),
            "a row cut at 1 reports itself complete: {row:?}"
        );

        // COUNTERWEIGHT: uncapped, the row reports its own length.
        let whole = broken_links(&store, 50).unwrap();
        let row = whole
            .iter()
            .find(|l| l.wikilink_text.eq_ignore_ascii_case("Daemon Architecture"))
            .expect("the dangling link must be reported");
        assert_eq!(
            row.suggested_total,
            row.suggested_target_uids.len(),
            "nothing was cut, so the row must not claim a larger population: {row:?}"
        );
    }

    /// nw-100: never advise fixing a link by pointing it at its own source.
    #[test]
    fn suggestions_never_include_the_source_note() {
        let notes = vec![
            NoteLite {
                uid: "note:self".to_string(),
                title: "Daily Log 2026-07-27".to_string(),
                file_path: "_logs/2026-07-27.md".to_string(),
                vault_uid: "vault:test".to_string(),
                pagerank_score: 0.0,
            },
            NoteLite {
                uid: "note:other".to_string(),
                title: "Daily Log 2026-07-27 Review".to_string(),
                file_path: "notes/review.md".to_string(),
                vault_uid: "vault:test".to_string(),
                pagerank_score: 0.0,
            },
        ];
        let (got, _) = suggest_targets("Daily Log 2026-07-27", &notes, 5, "note:self");
        assert!(
            !got.contains(&"note:self".to_string()),
            "must not suggest the source note itself, got: {got:?}"
        );
        assert!(got.contains(&"note:other".to_string()));
    }

    #[test]
    fn broken_links_includes_unresolved_and_dedups_ambiguous() {
        // BUG repro: a vault with a genuinely-unresolved [[GhostLink]] (no
        // target note) AND an ambiguous [[Dup]] (two notes titled "Dup").
        let (_dir, root) = make_vault(&[
            ("Alpha.md", "# Alpha\n\nSee [[GhostLink]] and [[Dup]].\n"),
            ("one/Dup.md", "# Dup\n\nfirst dup\n"),
            ("two/Dup.md", "# Dup\n\nsecond dup\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let broken = broken_links(&store, 5).unwrap();

        // GhostLink resolves to no note → must surface as broken.
        let ghost = broken
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("GhostLink"));
        assert!(
            ghost.is_some(),
            "genuinely-unresolved [[GhostLink]] must surface as broken, got: {:?}",
            broken.iter().map(|b| &b.wikilink_text).collect::<Vec<_>>()
        );

        // The ambiguous [[Dup]] must collapse to exactly ONE row, not one per
        // candidate note.
        let dup_rows: Vec<_> = broken
            .iter()
            .filter(|b| b.wikilink_text.eq_ignore_ascii_case("Dup"))
            .collect();
        assert_eq!(
            dup_rows.len(),
            1,
            "ambiguous [[Dup]] must produce exactly one row, got {}",
            dup_rows.len()
        );

        // doc-stats broken count must be > 0.
        let stats = doc_stats(&store, 5).unwrap();
        assert!(
            stats.unresolved_link_targets > 0,
            "doc-stats unresolved_link_targets must be > 0"
        );
    }

    #[test]
    fn orphans_list_island_but_not_allowlisted_index() {
        let (_dir, store) = f9_vault();
        let orphans = orphan_documents(&store, None, None, &[]).unwrap();
        let titles: Set<&str> = orphans.iter().map(|o| o.title.as_str()).collect();
        assert!(titles.contains("Island"), "Island should be an orphan");
        assert!(
            !titles.contains("Index"),
            "allowlisted index.md must not be an orphan"
        );
        // Alpha/Beta are linked, so never orphans.
        assert!(!titles.contains("Alpha"));
        assert!(!titles.contains("Beta"));
    }

    #[test]
    fn bounded_tag_graph_counts_ordinary_vault_exactly() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..400 {
            let rare = if i >= 398 { "rare, " } else { "" };
            // `mixed` is direct on half the notes and an inline section tag
            // on every note. It must count each carrier once across both
            // edge types. `sectioned` is section-only; `common` is direct.
            std::fs::write(
                dir.path().join(format!("note-{i}.md")),
                format!(
                    "---\ntags: [bulk, {rare}{}]\n---\n# Note {i}\n\nMixed #mixed section #sectioned.\n",
                    if i % 2 == 0 { "mixed, common" } else { "common" },
                ),
            )
            .unwrap();
        }
        let (_, store) = index_markdown_directory_in_memory(dir.path(), "default", "v").unwrap();
        for (tag, expected) in [("bulk", 400), ("rare", 2)] {
            let graph = tag_graph_bounded(&store, Some(tag), 20).unwrap();
            assert_eq!(graph["count"], expected);
            assert_eq!(graph["count_relation"], "eq");
            assert_eq!(graph["population_complete"], true);
            assert_eq!(tag_graph(&store, tag).unwrap().count, expected);
        }
        let graph = tag_graph_bounded(&store, Some("bulk"), 20).unwrap();
        let co_occurring = graph["co_occurring"].as_array().unwrap();
        let count_for = |tag: &str| {
            co_occurring
                .iter()
                .find(|row| row["tag"] == tag)
                .unwrap_or_else(|| panic!("missing co-occurring tag {tag}: {co_occurring:?}"))["count"]
                .as_u64()
                .unwrap()
        };
        assert_eq!(count_for("common"), 400);
        assert_eq!(count_for("sectioned"), 400);
        assert_eq!(
            count_for("mixed"),
            400,
            "direct and section membership is deduplicated per note"
        );
        assert_eq!(count_for("rare"), 2);

        let all = tag_graph_bounded(&store, None, 20).unwrap();
        assert_eq!(all["total"], 5);
        assert_eq!(all["total_relation"], "eq");
        assert_eq!(all["population_complete"], true);
        let graphs = all["tags"].as_array().unwrap();
        let graph_for = |tag: &str| {
            graphs
                .iter()
                .find(|graph| graph["tag"] == tag)
                .unwrap_or_else(|| panic!("missing graph {tag}: {graphs:?}"))
        };
        assert_eq!(graph_for("bulk")["count"], 400);
        assert_eq!(graph_for("common")["count"], 400);
        assert_eq!(graph_for("mixed")["count"], 400);
        assert_eq!(graph_for("sectioned")["count"], 400);
        assert_eq!(graph_for("rare")["count"], 2);
        let all_bulk_co = graph_for("bulk")["co_occurring"].as_array().unwrap();
        assert_eq!(
            all_bulk_co
                .iter()
                .find(|row| row["tag"] == "mixed")
                .unwrap()["count"],
            400
        );

        let limited = tag_graph_bounded(&store, None, 1).unwrap();
        assert_eq!(limited["total"], 5);
        assert_eq!(limited["returned"], 1);
        assert_eq!(limited["truncated"], true);
        assert_eq!(limited["population_complete"], true);
    }

    #[test]
    fn tag_graph_computes_co_occurrence() {
        let (_dir, store) = f9_vault();
        let tg = tag_graph(&store, "project").unwrap();
        assert_eq!(tg.tag, "project");
        assert_eq!(tg.count, 2, "two notes carry #project");
        // #urgent co-occurs with #project on Beta.
        let urgent = tg
            .co_occurring
            .iter()
            .find(|c| c.tag == "urgent")
            .expect("urgent should co-occur with project");
        assert_eq!(urgent.count, 1);
    }

    /// nw-172. A PARENT tag must match its nested descendants, and must never
    /// report a bare 0 for a tag that demonstrably has children.
    ///
    /// `#project` used to match only the literal tag and returned 0 while
    /// `project/nestweaver` returned 46 — indistinguishable from "no such
    /// tag", which is what made every `tags=["project"]` filter silently empty.
    #[test]
    fn a_parent_tag_matches_its_nested_descendants() {
        let (_dir, root) = make_vault(&[
            (
                "Alpha.md",
                "---\ntags: [project/nestweaver]\n---\n# Alpha\n",
            ),
            (
                "Beta.md",
                "---\ntags: [project/shot-insights, urgent]\n---\n# Beta\n",
            ),
            ("Gamma.md", "---\ntags: [project]\n---\n# Gamma\n"),
            // A tag that SHARES THE PREFIX but is not a child. A bare
            // `starts_with` would silently fold this in.
            ("Delta.md", "---\ntags: [projects]\n---\n# Delta\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let tg = tag_graph(&store, "project").unwrap();
        assert_eq!(
            tg.count, 3,
            "the parent must cover its two children plus its own exact use, and \
             must NOT include the unrelated `projects`: {tg:?}"
        );
        assert_eq!(tg.exact_count, 1, "only Gamma carries the bare tag");
        assert_eq!(
            tg.descendants,
            vec![
                "project/nestweaver".to_string(),
                "project/shot-insights".to_string()
            ],
            "the folded-in children are disclosed, so a caller can tell a busy \
             parent from a busy leaf"
        );

        // A descendant is part of the focus, not a co-occurrence — reporting
        // `project/nestweaver` as co-occurring with `project` would present the
        // hierarchy as a relationship.
        assert!(
            !tg.co_occurring
                .iter()
                .any(|c| c.tag.starts_with("project/")),
            "descendants must not appear as co-occurring tags: {tg:?}"
        );
        // A genuine co-occurrence still shows up.
        assert!(tg.co_occurring.iter().any(|c| c.tag == "urgent"));

        // The sibling prefix is its own tag and unaffected.
        let siblings = tag_graph(&store, "projects").unwrap();
        assert_eq!(siblings.count, 1);
        assert!(siblings.descendants.is_empty());

        // A leaf still behaves exactly as before.
        let leaf = tag_graph(&store, "project/nestweaver").unwrap();
        assert_eq!(leaf.count, 1);
        assert_eq!(leaf.exact_count, 1);
        assert!(leaf.descendants.is_empty());
    }

    #[test]
    fn tag_graph_all_returns_every_tag() {
        // Two notes: one tagged {#a, #b}, one tagged {#a}.
        let (_dir, root) = make_vault(&[
            ("One.md", "---\ntags: [a, b]\n---\n# One\n"),
            ("Two.md", "---\ntags: [a]\n---\n# Two\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let graphs = tag_graph_all(&store).unwrap();
        assert_eq!(graphs.len(), 2, "expected exactly two distinct tags");

        // Sorted by count desc, name asc → a (2) before b (1).
        let a = &graphs[0];
        assert_eq!(a.tag, "a");
        assert_eq!(a.count, 2, "two notes carry #a");
        let a_b = a
            .co_occurring
            .iter()
            .find(|c| c.tag == "b")
            .expect("b co-occurs with a");
        assert_eq!(a_b.count, 1);

        let b = &graphs[1];
        assert_eq!(b.tag, "b");
        assert_eq!(b.count, 1, "one note carries #b");
        let b_a = b
            .co_occurring
            .iter()
            .find(|c| c.tag == "a")
            .expect("a co-occurs with b");
        assert_eq!(b_a.count, 1);
    }

    #[test]
    fn tag_graph_all_empty_db_is_graceful() {
        let store = GraphStore::in_memory().unwrap();
        assert!(tag_graph_all(&store).unwrap().is_empty());
    }

    #[test]
    fn doc_stats_returns_every_key_with_its_population_named() {
        let (_dir, store) = f9_vault();
        let stats = doc_stats(&store, 10).unwrap();
        // Serialize and assert every key exists (graceful, all present).
        let v = serde_json::to_value(&stats).unwrap();
        for key in [
            "total_notes",
            "wikilink_edges",
            "unresolved_link_targets",
            "unresolved_link_section_targets",
            "orphans",
            "avg_outdegree",
            "top_tags",
            "notes_by_year",
        ] {
            assert!(v.get(key).is_some(), "missing doc_stats key: {key}");
        }
        assert_eq!(stats.total_notes, 6);
        assert!(stats.orphans >= 1, "Island is an orphan");
        assert!(stats.wikilink_edges > 0);
    }

    /// Deterministic Fisher-Yates over a fixed LCG, so the test needs no RNG
    /// crate and every run uses the same permutations.
    fn shuffled<T: Clone>(items: &[T], seed: u64) -> Vec<T> {
        let mut v = items.to_vec();
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        for i in (1..v.len()).rev() {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            v.swap(i, ((state >> 33) as usize) % (i + 1));
        }
        v
    }

    /// Sixty notes in four loosely bridged communities, with duplicate section
    /// links (parallel edges) and ties in PageRank so label choice is also
    /// exercised, as `(notes, edges)`.
    fn topic_fixture() -> (Vec<NoteLite>, Vec<(String, String)>) {
        let uid = |i: usize| format!("note-{i:03}");
        let notes: Vec<NoteLite> = (0..60)
            .map(|i| NoteLite {
                uid: uid(i),
                title: format!("Title {i:03}"),
                file_path: format!("n/{i:03}.md"),
                vault_uid: "v".to_string(),
                pagerank_score: if i % 7 == 0 { 0.25 } else { 0.0 },
            })
            .collect();
        let mut edges: Vec<(String, String)> = Vec::new();
        let mut state = 7u64;
        for g in 0..4 {
            for a in 0..15 {
                for b in 0..15 {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(11);
                    if a != b && (state >> 40).is_multiple_of(3) {
                        edges.push((uid(g * 15 + a), uid(g * 15 + b)));
                        if (state >> 20).is_multiple_of(4) {
                            // duplicate section link
                            edges.push((uid(g * 15 + a), uid(g * 15 + b)));
                        }
                    }
                }
            }
            // equal-weight bridges around the ring
            for k in 0..3 {
                edges.push((uid(g * 15 + k), uid(((g + 1) % 4) * 15 + 14 - k)));
            }
        }
        (notes, edges)
    }

    /// nw-958: the same notes and wikilinks, handed over in different store
    /// orders (reversed and seeded shuffles), must give identical clusters:
    /// ids, member lists and labels.
    #[test]
    fn topic_clusters_are_identical_for_any_store_order() {
        let (notes, edges) = topic_fixture();
        let baseline = topic_clusters_from(&notes, &edges, 0.5);
        assert!(baseline.len() >= 2, "fixture must form several clusters");
        let ids: Vec<u32> = baseline.iter().map(|c| c.cluster_id).collect();
        assert_eq!(ids, (0..baseline.len() as u32).collect::<Vec<_>>());
        assert!(
            baseline.windows(2).all(|w| {
                w[0].members.len() > w[1].members.len()
                    || (w[0].members.len() == w[1].members.len()
                        && w[0].members[0] < w[1].members[0])
            }),
            "ids run (size desc, lowest uid asc)"
        );

        type Order = (Vec<NoteLite>, Vec<(String, String)>);
        let mut orders: Vec<Order> = vec![(
            notes.iter().rev().cloned().collect(),
            edges.iter().rev().cloned().collect(),
        )];
        for seed in [11u64, 23, 47] {
            orders.push((shuffled(&notes, seed), shuffled(&edges, seed + 1000)));
        }
        let flat = |cs: &[TopicCluster]| {
            cs.iter()
                .map(|c| (c.cluster_id, c.members.clone(), c.label.clone()))
                .collect::<Vec<_>>()
        };
        for (i, (n, e)) in orders.iter().enumerate() {
            let got = topic_clusters_from(n, e, 0.5);
            assert_eq!(flat(&got), flat(&baseline), "order {i}");
            assert_eq!(
                serde_json::to_string(&got).unwrap(),
                serde_json::to_string(&baseline).unwrap(),
                "order {i}: serialised payload"
            );
        }
    }

    /// Build a store holding `notes` and `edges` (parallel links get one edge
    /// each) in exactly the given insertion order.
    fn topic_store_from(notes: &[NoteLite], edges: &[(String, String)]) -> GraphStore {
        use nestweaver_schema::{Note, NoteKind, Section, Vault};
        let store = GraphStore::in_memory().unwrap();
        store
            .insert_vault(&Vault {
                uid: "v".to_string(),
                name: "v".to_string(),
                root_path: "/v".to_string(),
                instance_id: "local".to_string(),
            })
            .unwrap();
        for n in notes {
            store
                .insert_note(&Note {
                    uid: n.uid.clone(),
                    vault_uid: n.vault_uid.clone(),
                    file_path: n.file_path.clone(),
                    title: n.title.clone(),
                    note_kind: NoteKind::General,
                    word_count: 1,
                    content_hash: n.uid.clone(),
                    frontmatter: None,
                    frontmatter_raw: None,
                    created_at: None,
                    modified_at: None,
                    pagerank_score: Some(n.pagerank_score),
                    embedding: None,
                })
                .unwrap();
            store
                .insert_section(&Section {
                    uid: format!("sec:{}", n.uid),
                    note_uid: n.uid.clone(),
                    heading_uid: None,
                    start_line: 1,
                    end_line: 2,
                    text_hash: "t".to_string(),
                    text_content: "body".to_string(),
                    word_count: 1,
                    pagerank_score: None,
                })
                .unwrap();
            store
                .batch_insert_note_section_edges(&[(n.uid.as_str(), &format!("sec:{}", n.uid))])
                .unwrap();
        }
        let secs: Vec<String> = edges.iter().map(|(s, _)| format!("sec:{s}")).collect();
        let links: Vec<(&str, &str, f32, &str, &str)> = edges
            .iter()
            .zip(&secs)
            .map(|((_, d), s)| (s.as_str(), d.as_str(), 1.0, "N", "N"))
            .collect();
        store.batch_insert_wikilink_to_note_edges(&links).unwrap();
        store
    }

    /// nw-958 (review finding 6): the same notes and links written into
    /// stores in different orders, read back through `topic_clusters` itself
    /// (`list_notes_lite` and `note_wikilink_edges`), serialise identically.
    #[test]
    fn topic_clusters_through_the_store_are_identical_for_any_insertion_order() {
        let (notes, edges) = topic_fixture();
        let base_store = topic_store_from(&notes, &edges);
        let baseline = serde_json::to_string(&topic_clusters(&base_store, 0.5).unwrap()).unwrap();
        assert!(baseline.len() > 2, "fixture must produce clusters");
        let base_notes: Vec<String> = base_store
            .list_notes_lite(None)
            .unwrap()
            .into_iter()
            .map(|n| n.uid)
            .collect();
        let base_edges = base_store.note_wikilink_edges().unwrap();

        type Order = (Vec<NoteLite>, Vec<(String, String)>);
        let mut orders: Vec<Order> = vec![(
            notes.iter().rev().cloned().collect(),
            edges.iter().rev().cloned().collect(),
        )];
        for seed in [11u64, 23, 47] {
            orders.push((shuffled(&notes, seed), shuffled(&edges, seed + 1000)));
        }
        let mut raw_order_differed = false;
        for (i, (n, e)) in orders.iter().enumerate() {
            let store = topic_store_from(n, e);
            let raw_notes: Vec<String> = store
                .list_notes_lite(None)
                .unwrap()
                .into_iter()
                .map(|n| n.uid)
                .collect();
            raw_order_differed |=
                raw_notes != base_notes || store.note_wikilink_edges().unwrap() != base_edges;
            let got = serde_json::to_string(&topic_clusters(&store, 0.5).unwrap()).unwrap();
            assert_eq!(got, baseline, "order {i}: serialised topic clusters");
        }
        assert!(
            raw_order_differed,
            "premise: the store must hand rows back in insertion-dependent order"
        );
    }

    /// nw-958 (review finding 2): PageRank scores that differ only in the
    /// last bit, in opposite directions between two stores, must not flip the
    /// label.
    #[test]
    fn label_ignores_last_bit_pagerank_differences() {
        let note = |uid: &str, title: &str, score: f64| NoteLite {
            uid: uid.to_string(),
            title: title.to_string(),
            file_path: format!("{uid}.md"),
            vault_uid: "v".to_string(),
            pagerank_score: score,
        };
        let base = 0.123_456_789_012_345_6_f64;
        let up = f64::from_bits(base.to_bits() + 1);
        let down = f64::from_bits(base.to_bits() - 1);
        let run_one = [note("a", "Alpha", up), note("b", "Beta", down)];
        let run_two = [note("a", "Alpha", down), note("b", "Beta", up)];
        let degree = [2usize, 2];
        let label = |notes: &[NoteLite; 2]| {
            let refs: Vec<&NoteLite> = notes.iter().collect();
            label_for(&[0, 1], &refs, &degree)
        };
        assert_eq!(label(&run_one), "Alpha", "tie resolves to the lowest uid");
        assert_eq!(label(&run_two), "Alpha");
        // A real difference still wins.
        let clear = [note("a", "Alpha", 0.1), note("b", "Beta", 0.2)];
        assert_eq!(label(&clear), "Beta");
    }

    #[test]
    fn topic_clusters_groups_linked_notes() {
        let (_dir, store) = f9_vault();
        let clusters = topic_clusters(&store, 0.5).unwrap();
        // Alpha<->Beta are mutually linked; they should land in one cluster
        // whose label is one of their titles.
        let alpha_cluster = clusters.iter().find(|c| {
            c.members.iter().any(|m| m.contains("Alpha")) || c.label == "Alpha" || c.label == "Beta"
        });
        assert!(
            alpha_cluster.is_some(),
            "expected a cluster containing the Alpha/Beta component"
        );
    }

    #[test]
    fn empty_db_is_graceful() {
        let store = GraphStore::in_memory().unwrap();
        assert!(broken_links(&store, 5).unwrap().is_empty());
        assert!(
            orphan_documents(&store, None, None, &[])
                .unwrap()
                .is_empty()
        );
        assert!(topic_clusters(&store, 0.5).unwrap().is_empty());
        let tg = tag_graph(&store, "anything").unwrap();
        assert_eq!(tg.count, 0);
        assert!(tg.co_occurring.is_empty());
        let stats = doc_stats(&store, 10).unwrap();
        assert_eq!(stats.total_notes, 0);
        assert_eq!(stats.orphans, 0);
        assert_eq!(stats.avg_outdegree, 0.0);
    }

    /// A three-note vault whose links name their targets exactly must lint
    /// clean: `[[Hub]]` and `[[Spoke]]` are exact, unique title matches, so
    /// they are resolved links (confidence 1.0) and appear on no broken or
    /// low-confidence list. COUNTERWEIGHT: `[[Missing]]` points at nothing,
    /// stays at 0.0 and is the one broken link.
    #[test]
    fn an_exact_unique_title_link_is_resolved_and_a_missing_one_stays_broken() {
        let (_dir, root) = make_vault(&[
            ("Hub.md", "# Hub\n\nSee [[Spoke]].\n"),
            ("Spoke.md", "# Spoke\n\nBack to [[hub]].\n"),
            ("Broken.md", "# Broken\n\nSee [[Missing]].\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();

        let links = broken_links(&store, 5).unwrap();
        assert_eq!(
            links.len(),
            1,
            "only [[Missing]] may be reported; exact unique titles are resolved: {links:?}"
        );
        let missing = &links[0];
        assert!(missing.wikilink_text.eq_ignore_ascii_case("Missing"));
        assert_eq!(missing.confidence, 0.0);
        assert!(missing.is_broken() && missing.is_unresolved());

        let stats = doc_stats(&store, 5).unwrap();
        assert_eq!(stats.unresolved_link_targets, 1);
        assert_eq!(stats.ambiguous_link_targets, 0);
        assert_eq!(stats.low_confidence_link_targets, 0);

        let lint = crate::brain_memory::memory_lint(&store, 0.0).unwrap();
        assert_eq!(
            lint.broken_wikilinks.len(),
            1,
            "{:?}",
            lint.broken_wikilinks
        );
        assert!(lint.low_confidence_wikilinks.is_empty());
    }

    #[test]
    fn normalization_collision_counts_source_but_never_suggests_it() {
        let (_dir, root) = make_vault(&[
            ("Man\u{303}ana.md", "# Origin\n\n[[Mañana]]\n"),
            ("Mañana.markdown", "# Second\n"),
        ]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let links = broken_links(&store, 5).unwrap();
        let link = links
            .iter()
            .find(|link| link.wikilink_text == "Mañana")
            .unwrap();
        assert!(link.is_ambiguous(), "{link:?}");
        assert_eq!(link.candidate_count, 2);
        assert_eq!(link.suggested_target_uids.len(), 1);
        assert_ne!(link.suggested_target_uids[0], link.source_uid);
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
    }

    #[test]
    fn normalization_collision_is_reported_as_ambiguous_without_an_edge() {
        let (_dir, root) = make_vault(&[
            ("a/Man\u{303}ana.md", "# First\n"),
            ("b/Mañana.md", "# Second\n"),
            ("source.md", "# Source\n\n[[Mañana]]\n"),
        ]);
        let (_, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let links = broken_links(&store, 5).unwrap();
        let link = links
            .iter()
            .find(|link| link.wikilink_text == "Mañana")
            .unwrap();
        assert!(link.is_ambiguous() && !link.is_unresolved(), "{link:?}");
        assert_eq!(link.candidate_count, 2);
        assert_eq!(link.suggested_target_uids.len(), 2);
        assert!(link.resolved_target_uid.is_none());
        let paths: std::collections::HashSet<_> = store
            .list_notes(None)
            .unwrap()
            .into_iter()
            .filter(|note| link.suggested_target_uids.contains(&note.uid))
            .map(|note| note.file_path)
            .collect();
        assert_eq!(
            paths,
            std::collections::HashSet::from([
                "a/Man\u{303}ana.md".to_string(),
                "b/Mañana.md".to_string(),
            ])
        );
        assert_eq!(store.count_wikilink_edges().unwrap(), 0);
        let stats = doc_stats(&store, 0).unwrap();
        assert_eq!(stats.ambiguous_link_targets, 1);
        assert_eq!(stats.unresolved_link_targets, 0);
    }

    /// Ambiguous links (several candidates) are broken; a proximity-narrowed
    /// or otherwise lower-tier resolution to ONE note is low confidence and
    /// is not broken.
    #[test]
    fn ambiguous_links_are_broken_and_lower_tier_links_are_low_confidence() {
        let (_dir, store) = f9_vault();
        let links = broken_links(&store, 5).unwrap();
        let dup = links
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("Dup"))
            .expect("[[Dup]] names two notes");
        assert!(dup.is_ambiguous() && dup.is_broken(), "{dup:?}");
        assert_eq!(dup.candidate_count, 2);

        let (_dir, root) = make_vault(&[
            ("folder/a.md", "# A\n\nSee [[Sibling]].\n"),
            ("folder/Sibling.md", "# One\n"),
            ("other/Sibling.md", "# Two\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let links = broken_links(&store, 5).unwrap();
        let sibling = links
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("Sibling"))
            .expect("the same-folder pick among two files is a lower-tier resolution");
        assert!(sibling.confidence < 1.0);
        assert!(
            !sibling.is_broken() && !sibling.is_ambiguous(),
            "{sibling:?}"
        );
        let stats = doc_stats(&store, 5).unwrap();
        assert_eq!(stats.unresolved_link_targets, 0);
        assert_eq!(stats.ambiguous_link_targets, 0);
        assert_eq!(stats.low_confidence_link_targets, 1);
    }

    /// A unique filename stem is NOT an exact unique match when a different
    /// note carries the same name as its title: two notes answer to the name,
    /// so the filename pick stays below 1.0 and visible for review.
    #[test]
    fn a_unique_stem_that_another_note_uses_as_a_title_stays_low_confidence() {
        let (_dir, root) = make_vault(&[
            ("a.md", "# A\n\nSee [[Plan]].\n"),
            ("Plan.md", "# The Plan File\n"),
            ("notes/other.md", "# Plan\n"),
        ]);
        let (_res, store) = index_markdown_directory_in_memory(&root, "default", "v").unwrap();
        let links = broken_links(&store, 5).unwrap();
        let plan = links
            .iter()
            .find(|b| b.wikilink_text.eq_ignore_ascii_case("Plan"))
            .expect("a filename pick contested by a title must stay reviewable");
        assert!(plan.confidence < 1.0 && !plan.is_broken(), "{plan:?}");
    }
}
