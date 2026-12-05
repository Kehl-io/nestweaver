//! Durable decode-quality evidence for indexed vault notes.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const SUFFIX: &str = ".lossy-notes.json";
const MAX_BYTES: u64 = 16 * 1024 * 1024;
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Paths are vault-relative; the outer key is the canonical vault root.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LossyNotes {
    pub brain_uuid: String,
    pub publication_uuid: String,
    /// Path -> graph generation at which its lossy bytes were indexed.
    pub vaults: BTreeMap<String, BTreeMap<String, u64>>,
}

impl LossyNotes {
    pub fn matches_store(&self, store: &nestweaver_store::GraphStore) -> bool {
        store
            .publication_identity()
            .ok()
            .flatten()
            .is_some_and(|identity| {
                self.brain_uuid == identity.brain_uuid
                    && self.publication_uuid == identity.publication_uuid
            })
    }

    pub fn generations_at_most(&self, generation: u64) -> bool {
        self.vaults
            .values()
            .flat_map(|paths| paths.values())
            .all(|observed| *observed <= generation)
    }
}

pub fn load(db_path: &Path) -> anyhow::Result<LossyNotes> {
    Ok(load_if_present(db_path)?.unwrap_or_default())
}

pub fn load_if_present(db_path: &Path) -> anyhow::Result<Option<LossyNotes>> {
    let path = crate::sidecar_path(db_path, SUFFIX);
    load_path(&path)
}

pub fn load_path(path: &Path) -> anyhow::Result<Option<LossyNotes>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "decode-quality sidecar is not a regular file"
    );
    let mut bytes = Vec::new();
    use std::io::Read;
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "decode-quality sidecar exceeds byte limit"
    );
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// Forget one removed vault without touching any other vault's observations.
pub fn forget_vault(db_path: &Path, root: &Path) -> anyhow::Result<()> {
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(mut data) = load_if_present(db_path)? else {
        return Ok(());
    };
    if data
        .vaults
        .remove(root.to_string_lossy().as_ref())
        .is_none()
    {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&data)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(
        &crate::sidecar_path(db_path, SUFFIX),
        |file| {
            use std::io::Write;
            file.write_all(&bytes)
        },
    )?;
    Ok(())
}

/// Carry only this watch batch's observations from its reserved generation to
/// the successfully published generation. A later graph write makes them
/// unknown again rather than turning old evidence into a current assertion.
pub(crate) fn finish_watch_batch(
    store: &nestweaver_store::GraphStore,
    root: &Path,
    paths: &[std::path::PathBuf],
    reserved: u64,
    published: u64,
) -> anyhow::Result<()> {
    let Some(db) = store.db_path() else {
        return Ok(());
    };
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(mut data) = load_if_present(db)? else {
        return Ok(());
    };
    if !data.matches_store(store)
        || store.graph_generation() != published
        || store.is_index_publication_dirty()
    {
        return Ok(());
    }
    let Some(records) = data.vaults.get_mut(root.to_string_lossy().as_ref()) else {
        return Ok(());
    };
    let mut changed = false;
    for path in paths {
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        if let Some(generation) = records.get_mut(relative.to_string_lossy().as_ref())
            && *generation == reserved
        {
            *generation = published;
            changed = true;
        }
    }
    if !changed {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&data)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(
        &crate::sidecar_path(db, SUFFIX),
        |file| {
            use std::io::Write;
            file.write_all(&bytes)
        },
    )?;
    Ok(())
}

/// `None` quality means unknown and never clears prior evidence. Full scans
/// remove rows not among the successfully indexed notes; incremental scans
/// remove only explicitly deleted paths.
pub(crate) fn update(
    store: &nestweaver_store::GraphStore,
    root: &Path,
    updates: &[(String, Option<bool>)],
    removed: &[String],
    full: bool,
    generation: u64,
) -> anyhow::Result<()> {
    let Some(db_path) = store.db_path() else {
        return Ok(());
    };
    let identity = store
        .publication_identity()?
        .ok_or_else(|| anyhow::anyhow!("graph publication identity unavailable"))?;
    let _guard = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut data = load(db_path)?;
    if data.brain_uuid != identity.brain_uuid || data.publication_uuid != identity.publication_uuid
    {
        data = LossyNotes {
            brain_uuid: identity.brain_uuid,
            publication_uuid: identity.publication_uuid,
            vaults: BTreeMap::new(),
        };
    }
    let before = data.clone();
    let key = root.to_string_lossy().into_owned();
    let entries = data.vaults.entry(key.clone()).or_default();
    if full {
        let present: BTreeSet<&str> = updates.iter().map(|(path, _)| path.as_str()).collect();
        entries.retain(|path, _| present.contains(path.as_str()));
    }
    for path in removed {
        entries.remove(path);
    }
    for (path, quality) in updates {
        match quality {
            Some(true) => {
                entries.insert(path.clone(), generation);
            }
            Some(false) => {
                entries.remove(path);
            }
            None => {}
        }
    }
    if data == before && crate::sidecar_path(db_path, SUFFIX).exists() {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&data)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "decode-quality sidecar exceeds byte limit"
    );
    nestweaver_store::durable_sidecar::atomic_replace_file(
        &crate::sidecar_path(db_path, SUFFIX),
        |file| {
            use std::io::Write;
            file.write_all(&bytes)
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_one_vault_preserves_other_vault_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        update(
            &store,
            &a,
            &[("one.md".to_string(), Some(true))],
            &[],
            true,
            3,
        )
        .unwrap();
        update(
            &store,
            &b,
            &[("two.md".to_string(), Some(true))],
            &[],
            true,
            3,
        )
        .unwrap();
        forget_vault(&db, &a).unwrap();
        let records = load(&db).unwrap();
        assert!(records.matches_store(&store));
        assert!(!records.vaults.contains_key(a.to_str().unwrap()));
        assert_eq!(records.vaults[b.to_str().unwrap()]["two.md"], 3);
    }
}
