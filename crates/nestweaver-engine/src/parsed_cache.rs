//! The parse cache: every indexed file's parse, keyed by content hash.
//!
//! Two files beside the database:
//!
//! * `<db>.parsed_cache.bin`, the base: one MessagePack map, replaced
//!   atomically by a full index ([`ParsedCache::save`]);
//! * `<db>.parsed_cache.log`, an append-only log of entries added since
//!   ([`append_entries`]): incremental and watcher writes and the
//!   whole-graph cross-repo inference add a few parses without rewriting the
//!   base. A full save folds the log into the base and removes it; a log
//!   that outgrows the base is compacted the same way.
//!
//! Loading reads the base, then the log (a torn tail is ignored). A
//! long-lived reader keeps its cache and [`ParsedCache::refresh`]es it,
//! which reads only log records added since, unless the base was replaced.
//!
//! Writers within one process serialize on a lock and merge instead of
//! overwriting: a full save keeps entries another writer added after this
//! cache was loaded.
//!
//! Invariant: only the process holding the database's write lease writes
//! these files (one writer process at a time). The in-process lock is the
//! only coordination, so appends from two processes could interleave; the
//! lease is what rules that out. Debug builds assert that nobody else
//! changed the log since this process last appended to it.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use nestweaver_parser::{AstTypeBinding, RawReference, RawSymbol};
use serde::{Deserialize, Serialize};

/// Bump whenever a parser or query change alters what a file parses to: the
/// cache is keyed by content hash alone, so an unchanged file would otherwise
/// keep its old parse through every non-`--force` index.
///
/// 2 — nw-688: JS/TS test blocks are named `<runner> <title>`, `require()` is
///     the only call-shaped import, and package bindings are recorded.
/// 3 — exact import bindings, Swift receivers, async function values.
/// 4 — star exports, parameter defaults, macro mapping receivers, and lexical
///     declaration byte scopes. These changes share one unreleased cache version.
/// 5 — Rust inline-module functions and exact unit/member-return evidence;
///     CommonJS literal methods and implicit constructor fields.
/// 6 — nw-113: a JS/TS/Python/PHP file with a call outside every
///     code-bearing span gains a `<module>` owner symbol (`module_init`),
///     except a broken file with no real symbols or a lowercase JSX tag.
///     Also: JS/TS generators are functions that scope their parameters,
///     `.js` bare-parameter arrows are functions, `catch`/`for` bindings are
///     clause-scoped, ESM imports are hoisted, TS `import x = require` binds,
///     and `.ts`/`.tsx` keep their own type bindings.
/// 7 — nw-787: nested JS/TS function declarations emit a
///     `HoistedDeclaration` reference recording the region they are visible
///     in (function-body hoisting, or the block in strict code).
/// 8 — Go import references carry their explicit package name as
///     `receiver`, Kotlin/Java files emit their package clause as a
///     `PackageBinding`, and Python `import a.b as c` emits the import and
///     its `ImportAlias`. Same unreleased version: `new Foo()` captures in
///     Java/C#/PHP/C++/Scala/Groovy/Dart, Rust turbofish calls, bare TS/JS
///     decorators, Go method `parent_name` (the receiver type), return types
///     that end before a one-line body, and one JS/TS `this.x =` property
///     per class.
/// 9 — scoped Go bindings and pointer/qualified composite literal evidence.
/// 10 — canonical single Go result types and complete Go declaration shadow names.
/// 11 — Go initializer and case/default bindings retain their implicit block lifetime.
/// 12 — tree-sitter-scala 0.26.3 recovers case-clause declarations and calls
///      previously missed by 0.26.2, including local case classes.
/// 13 — PHP namespace regions, categorized use aliases and named-call identities
///      preserve repo-wide function lookup across unchanged source.
/// 14 — Dart 0.3 renames declaration nodes and PowerShell 0.26.6 repairs
///      native-command argument parsing; discard facts from the older grammars.
/// 15 — PHP static-call and class-owner facts; older records cannot safely
///      participate in the dedicated static-method resolver.
/// 16 — Anonymous JS/TS default callable exports own their deferred bodies;
///      Svelte/Vue/Astro callable spans skip destructured/default parameters.
/// 17 — Scala 0.26.9 repairs Scala 2 given/enum identifiers, typed lambdas,
///      inheritance and expression boundaries. Tree-sitter 0.27.2 also fixes
///      native traversal and error detection; discard earlier parser facts.
/// 18 — Pascal, Elixir, SystemVerilog, SQL and Objective-C query captures
///      change parsed symbols; discard earlier parser facts.
/// 19 — nw-798/nw-964/nw-965: TS constructor parameter properties as class
///      fields, Rust format-string captures, and trimmed end lines with Scala
///      local and C/C++ object-like #define symbol repairs; discard earlier facts.
/// 20 — TS export-clause visibility, C/C++ and Go value reads, C/C++
///      macro aliases, and Go/C# explicit generic calls change parser facts.
/// 23 — nw-809: destructured whole-module bindings and App/Main roots change
///      parser facts; discard earlier facts.
/// 24 — nw-1054: C declaration-byte reads, C++ qualified constants and enum
///      scopes change parser facts; discard earlier facts.
/// 25 — C# 0.25 and Scala 0.26.15 change declaration and call captures;
///      discard facts from the earlier grammars.
/// 26 — Recover declarations and references around supported SQLite trigger
///      boundaries; discard facts from the original error-recovery tree.
/// 27 — Reparse facts captured by the previous PHP, C#, and Swift grammars.
const CACHE_VERSION: u32 = 27;

/// A log larger than this (and than the base) is folded into the base.
const LOG_COMPACT_MIN_BYTES: u64 = 64 * 1024 * 1024;

/// Upper bound on one log record, so a corrupt length cannot allocate
/// without bound.
const MAX_LOG_RECORD_BYTES: u32 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedParseResult {
    pub symbols: Vec<RawSymbol>,
    pub references: Vec<RawReference>,
    pub type_bindings: Vec<AstTypeBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_parse_reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ParsedCacheFile {
    version: u32,
    entries: HashMap<String, CachedParseResult>,
}

/// The base file, serialized from borrowed entries (no copy of the map).
#[derive(Serialize)]
struct ParsedCacheFileRef<'a, 'b> {
    version: u32,
    entries: &'b HashMap<&'a str, &'a CachedParseResult>,
}

/// One log record: `u32` little-endian length, then this in MessagePack.
#[derive(Serialize, Deserialize)]
struct LogRecord<'a> {
    version: u32,
    #[serde(borrow)]
    hash: std::borrow::Cow<'a, str>,
    entry: std::borrow::Cow<'a, CachedParseResult>,
}

/// Per log: the length this process last left it at, all complete records.
static VALID_LOG_LEN: std::sync::LazyLock<std::sync::Mutex<HashMap<PathBuf, u64>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Serializes every write to a cache in this process.
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn write_lock() -> std::sync::MutexGuard<'static, ()> {
    WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `<db>.parsed_cache.log` for the base at `path`.
pub fn log_path(path: &Path) -> PathBuf {
    path.with_extension("log")
}

/// What identifies one version of the base file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

fn identity(path: &Path) -> Option<FileIdentity> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileIdentity {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        inode: std::os::unix::fs::MetadataExt::ino(&meta),
    })
}

pub struct ParsedCache {
    entries: HashMap<String, CachedParseResult>,
    /// Keys present when loaded (base and log): a save keeps disk entries
    /// outside this set, which another writer added meanwhile, and drops
    /// ones inside it that this cache evicted.
    loaded_keys: HashSet<String>,
    base: Option<FileIdentity>,
    /// Log bytes already applied.
    log_offset: u64,
}

fn read_base(path: &Path) -> HashMap<String, CachedParseResult> {
    match std::fs::read(path) {
        Ok(data) => match rmp_serde::from_slice::<ParsedCacheFile>(&data) {
            Ok(file) if file.version == CACHE_VERSION => file.entries,
            Ok(_) => {
                tracing::debug!("parsed cache version mismatch, starting fresh");
                HashMap::new()
            }
            Err(_) => {
                tracing::debug!("parsed cache corrupt or unreadable, starting fresh");
                HashMap::new()
            }
        },
        Err(_) => HashMap::new(),
    }
}

/// Apply log records from byte `offset` on; returns the offset after the
/// last complete record. A torn or corrupt tail ends the read.
fn read_log(path: &Path, offset: u64, mut apply: impl FnMut(String, CachedParseResult)) -> u64 {
    let Ok(mut file) = std::fs::File::open(log_path(path)) else {
        return offset;
    };
    if file.seek(std::io::SeekFrom::Start(offset)).is_err() {
        return offset;
    }
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return offset;
    }
    let mut at = 0usize;
    while bytes.len() - at >= 4 {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
        if len > MAX_LOG_RECORD_BYTES || bytes.len() - at - 4 < len as usize {
            break;
        }
        let body = &bytes[at + 4..at + 4 + len as usize];
        match rmp_serde::from_slice::<LogRecord<'_>>(body) {
            Ok(record) => {
                if record.version == CACHE_VERSION {
                    apply(record.hash.into_owned(), record.entry.into_owned());
                }
            }
            Err(_) => break,
        }
        at += 4 + len as usize;
    }
    offset + at as u64
}

fn log_len(path: &Path) -> u64 {
    std::fs::metadata(log_path(path))
        .map(|meta| meta.len())
        .unwrap_or(0)
}

impl ParsedCache {
    /// Load a parsed cache from disk (base, then log). Returns an empty
    /// cache on missing/corrupt/version-mismatch files.
    pub fn load(path: &Path) -> Self {
        let base = identity(path);
        let mut entries = read_base(path);
        let log_offset = read_log(path, 0, |hash, entry| {
            entries.insert(hash, entry);
        });
        let loaded_keys = entries.keys().cloned().collect();
        Self {
            entries,
            loaded_keys,
            base,
            log_offset,
        }
    }

    /// A cache that has read nothing yet: its first [`Self::refresh`] loads
    /// the files.
    pub fn empty() -> Self {
        Self {
            entries: HashMap::new(),
            loaded_keys: HashSet::new(),
            base: None,
            log_offset: 0,
        }
    }

    /// Catch up with what other writers added since this cache was loaded:
    /// only new log records, unless the base was replaced (then a reload).
    pub fn refresh(&mut self, path: &Path) {
        if identity(path) != self.base || log_len(path) < self.log_offset {
            *self = Self::load(path);
            return;
        }
        let entries = &mut self.entries;
        let loaded_keys = &mut self.loaded_keys;
        self.log_offset = read_log(path, self.log_offset, |hash, entry| {
            loaded_keys.insert(hash.clone());
            entries.insert(hash, entry);
        });
    }

    /// Look up a cached parse result by content hash.
    pub fn get(&self, content_hash: &str) -> Option<&CachedParseResult> {
        self.entries.get(content_hash)
    }

    /// Insert or update a cached parse result keyed by content hash.
    pub fn insert(&mut self, content_hash: String, result: CachedParseResult) {
        self.entries.insert(content_hash, result);
    }

    /// Persist the cache as the new base (atomic temp file + rename) and
    /// remove the log it supersedes.
    ///
    /// Merge, not overwrite: under the write lock, entries another writer
    /// put on disk after this cache was loaded (a full index of another
    /// repository, a log append) are kept.
    pub fn save(&self, path: &Path) -> Result<(), anyhow::Error> {
        let _lock = write_lock();
        let keep =
            |hash: &str| !self.loaded_keys.contains(hash) && !self.entries.contains_key(hash);
        let mut newer = HashMap::new();
        if identity(path) != self.base || log_len(path) < self.log_offset {
            // Another full save replaced the base: merge all of it.
            let mut disk = Self::load(path);
            disk.entries.retain(|hash, _| keep(hash));
            newer = disk.entries;
        } else {
            // Only the log grew: merge just its new records.
            read_log(path, self.log_offset, |hash, entry| {
                if keep(&hash) {
                    newer.insert(hash, entry);
                }
            });
        }
        let mut entries: HashMap<&str, &CachedParseResult> =
            HashMap::with_capacity(self.entries.len() + newer.len());
        for (hash, entry) in self.entries.iter().chain(newer.iter()) {
            entries.insert(hash.as_str(), entry);
        }
        write_base(path, &entries)?;
        remove_log(path);
        Ok(())
    }

    /// Number of entries in the cache.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Evict entries whose content hash is not in `live_hashes`
    /// (i.e. files that were deleted or renamed since the last run).
    pub fn retain_hashes(&mut self, live_hashes: &std::collections::HashSet<String>) {
        self.entries.retain(|hash, _| live_hashes.contains(hash));
    }
}

fn write_base(
    path: &Path,
    entries: &HashMap<&str, &CachedParseResult>,
) -> Result<(), anyhow::Error> {
    let file = ParsedCacheFileRef {
        version: CACHE_VERSION,
        entries,
    };
    // Optional parser fields may be omitted. Named fields keep that omission
    // from shifting the remaining fields in MessagePack's positional encoding.
    let data = rmp_serde::to_vec_named(&file).map_err(|e| anyhow::anyhow!("serialize: {e}"))?;
    nestweaver_store::durable_sidecar::atomic_replace_file(path, |out| out.write_all(&data))
        .map_err(|e| anyhow::anyhow!("write: {e}"))?;
    Ok(())
}

/// Forget the log length this process recorded, as a new process would
/// not know it (tests that damage the log by hand).
#[cfg(test)]
pub(crate) fn forget_log_length(path: &Path) {
    VALID_LOG_LEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&log_path(path));
}

fn remove_log(path: &Path) {
    VALID_LOG_LEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&log_path(path));
    match std::fs::remove_file(log_path(path)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, "could not remove the parse cache log"),
    }
}

/// Add `entries` to the cache at `path` by appending to its log: no base
/// rewrite. Best effort (a lost entry costs a later re-parse). A log that
/// has outgrown the base is folded into it.
///
/// Safe only under the database write lease: this process must be the one
/// writer process (see the module doc).
pub fn append_entries<'a>(
    path: &Path,
    entries: impl IntoIterator<Item = (&'a str, &'a CachedParseResult)>,
) {
    if let Err(error) = append_entries_checked(path, entries) {
        tracing::warn!(%error, "could not append to the parse cache log");
    }
}

pub(crate) fn append_entries_checked<'a>(
    path: &Path,
    entries: impl IntoIterator<Item = (&'a str, &'a CachedParseResult)>,
) -> Result<(), anyhow::Error> {
    let mut buffer = Vec::new();
    for (hash, entry) in entries {
        let record = LogRecord {
            version: CACHE_VERSION,
            hash: std::borrow::Cow::Borrowed(hash),
            entry: std::borrow::Cow::Borrowed(entry),
        };
        match rmp_serde::to_vec_named(&record) {
            Ok(body) if body.len() <= MAX_LOG_RECORD_BYTES as usize => {
                buffer.extend_from_slice(&(body.len() as u32).to_le_bytes());
                buffer.extend_from_slice(&body);
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "could not serialize a parse cache entry"),
        }
    }
    if buffer.is_empty() {
        return Ok(());
    }
    let _lock = write_lock();
    let log = log_path(path);
    // A torn or corrupt tail (a crash mid-append) would hide every record
    // appended after it: cut the log back to its last complete record
    // first. Checked only when the log is not the length this process
    // last left it.
    let current = log_len(path);
    let known = VALID_LOG_LEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&log)
        .copied();
    // One writer process: once this process has appended, only it (or its
    // own saves, which forget the length) changes the log.
    debug_assert!(
        known.is_none_or(|known| known == current),
        "the parse cache log {} changed outside this process ({known:?} -> {current} bytes): \
         only the database write lease holder may write it",
        log.display()
    );
    if current > 0 && known != Some(current) {
        let valid = read_log(path, 0, |_, _| {});
        if valid < current
            && let Err(error) = std::fs::OpenOptions::new()
                .write(true)
                .open(&log)
                .and_then(|file| file.set_len(valid))
        {
            tracing::warn!(%error, "could not cut a torn parse cache log");
            return Err(error.into());
        }
    }
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .and_then(|mut file| file.write_all(&buffer));
    if let Err(error) = written {
        tracing::warn!(%error, path = %log.display(), "could not append to the parse cache log");
        VALID_LOG_LEN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&log);
        return Err(error.into());
    }
    VALID_LOG_LEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(log.clone(), log_len(path));
    let base_len = identity(path).map(|id| id.len).unwrap_or(0);
    let log_len = log_len(path);
    if log_len > LOG_COMPACT_MIN_BYTES && log_len > base_len {
        let cache = ParsedCache::load(path);
        let entries: HashMap<&str, &CachedParseResult> = cache
            .entries
            .iter()
            .map(|(hash, entry)| (hash.as_str(), entry))
            .collect();
        match write_base(path, &entries) {
            Ok(()) => remove_log(path),
            Err(error) => tracing::warn!(%error, "could not compact the parse cache log"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nestweaver_parser::{AstTypeBinding, RawReference, RawSymbol};
    use nestweaver_schema::{SymbolKind, Visibility};

    fn sample_result() -> CachedParseResult {
        CachedParseResult {
            symbols: vec![RawSymbol {
                name: "hello".into(),
                kind: SymbolKind::Function,
                start_line: 1,
                end_line: 3,
                start_byte: None,
                end_byte: None,
                same_line_ordinal: 0,
                canonical_ordinal: 0,
                signature: "fn hello()".into(),
                content_hash: "abc123".into(),
                is_entry_point: false,
                entry_point_kind: None,
                visibility: Visibility::Public,
                type_info: None,
                parent_name: None,
                scope_chain: None,
            }],
            references: vec![RawReference {
                scope: None,
                name: "world".into(),
                kind: nestweaver_parser::ReferenceKind::Call,
                start_line: 2,
                start_byte: None,
                context: String::new(),
                receiver: None,
            }],
            type_bindings: vec![AstTypeBinding {
                scope: None,
                var_name: "x".into(),
                type_name: "i32".into(),
                line: 1,
                kind: nestweaver_parser::AstBindingKind::Annotation,
            }],
            partial_parse_reason: None,
        }
    }

    #[test]
    fn round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.parsed_cache.bin");

        let mut cache = ParsedCache::load(&path);
        assert!(cache.is_empty());

        cache.insert("hash1".into(), sample_result());
        cache.insert("hash2".into(), sample_result());
        assert_eq!(cache.len(), 2);

        cache.save(&path).unwrap();

        let loaded = ParsedCache::load(&path);
        assert_eq!(loaded.len(), 2);
        assert!(loaded.get("hash1").is_some());
        assert!(loaded.get("hash2").is_some());
        assert!(loaded.get("nonexistent").is_none());

        let result = loaded.get("hash1").unwrap();
        assert_eq!(result.symbols.len(), 1);
        assert_eq!(result.symbols[0].name, "hello");
        assert_eq!(result.references.len(), 1);
        assert_eq!(result.references[0].name, "world");
        assert_eq!(result.type_bindings.len(), 1);
        assert_eq!(result.type_bindings[0].var_name, "x");
    }

    #[test]
    fn generation14_go_named_return_cache_is_not_reused_for_unchanged_source() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("parse.bin");
        let source = "package app\nfunc Named() (items []Store) { return nil }\n";
        let parsed = nestweaver_parser::parse_source(Path::new("app.go"), source).unwrap();
        let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        let mut old = CachedParseResult {
            symbols: parsed.symbols,
            references: parsed.references,
            type_bindings: parsed.type_bindings,
            partial_parse_reason: parsed.partial_parse_reason,
        };
        for symbol in &mut old.symbols {
            if symbol.name == "Named" {
                symbol.type_info.as_mut().unwrap().return_type = Some("(items []Store)".into());
            }
        }
        for binding in &mut old.type_bindings {
            if binding.var_name == "Named" {
                binding.type_name = "(items []Store)".into();
            }
        }
        let file = ParsedCacheFile {
            version: 9,
            entries: HashMap::from([(hash.clone(), old.clone())]),
        };
        std::fs::write(&path, rmp_serde::to_vec_named(&file).unwrap()).unwrap();
        let record = LogRecord {
            version: 9,
            hash: std::borrow::Cow::Borrowed(&hash),
            entry: std::borrow::Cow::Borrowed(&old),
        };
        let encoded = rmp_serde::to_vec_named(&record).unwrap();
        let mut log = (encoded.len() as u32).to_le_bytes().to_vec();
        log.extend(encoded);
        std::fs::write(log_path(&path), log).unwrap();
        assert!(
            ParsedCache::load(&path).get(&hash).is_none(),
            "unchanged source must not reuse generation14 named-return facts"
        );
        let fresh = nestweaver_parser::parse_source(Path::new("app.go"), source).unwrap();
        let result = fresh
            .symbols
            .iter()
            .find(|symbol| symbol.name == "Named")
            .unwrap();
        assert_eq!(
            result.type_info.as_ref().unwrap().return_type.as_deref(),
            Some("[]Store")
        );
    }

    const SCALA_CASE_CLAUSE_SOURCE: &str = "object Main {\n def helper(x: Int): Int = x\n def run(x: Int): Int = x match {\n  case 1 =>\n   case class Local(value: Int)\n   helper(Local(1).value)\n  case _ => helper(0)\n }\n}\n";

    fn legacy_scala_case_clause_parse() -> (String, CachedParseResult) {
        let parsed =
            nestweaver_parser::parse_source(Path::new("Main.scala"), SCALA_CASE_CLAUSE_SOURCE)
                .unwrap();
        assert!(!parsed.has_syntax_errors);
        let mut stale = CachedParseResult {
            symbols: parsed.symbols,
            references: parsed.references,
            type_bindings: parsed.type_bindings,
            partial_parse_reason: parsed.partial_parse_reason,
        };
        let local = stale.symbols.iter().find(|s| s.name == "Local").unwrap();
        assert_eq!(local.kind, SymbolKind::Class);
        assert_eq!(local.start_line, 5);
        assert_eq!(stale.symbols.len(), 4);
        // Model the observed 0.26.2 parse, not an empty-cache miss: Main,
        // helper, run and their type facts survive under the SAME content key.
        stale.symbols.retain(|s| s.name != "Local");
        assert_eq!(
            stale
                .symbols
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["Main", "helper", "run"]
        );
        assert_eq!(
            stale
                .references
                .iter()
                .filter(|r| r.start_line == 6)
                .count(),
            2
        );
        stale.references.retain(|r| r.start_line != 6);
        assert!(stale.references.iter().any(|r| r.name == "helper"));
        assert!(!stale.type_bindings.is_empty());
        let hash = blake3::hash(SCALA_CASE_CLAUSE_SOURCE.as_bytes())
            .to_hex()
            .to_string();
        (hash, stale)
    }

    fn seed_scala_version11_cache(path: &Path, hash: &str, stale: &CachedParseResult) {
        let file = ParsedCacheFile {
            version: 11,
            entries: HashMap::from([(hash.to_string(), stale.clone())]),
        };
        std::fs::write(path, rmp_serde::to_vec_named(&file).unwrap()).unwrap();
        let record = LogRecord {
            version: 11,
            hash: std::borrow::Cow::Borrowed(hash),
            entry: std::borrow::Cow::Borrowed(stale),
        };
        let encoded = rmp_serde::to_vec_named(&record).unwrap();
        let mut log = (encoded.len() as u32).to_le_bytes().to_vec();
        log.extend(encoded);
        std::fs::write(log_path(path), log).unwrap();
    }

    #[test]
    fn scala_version11_base_and_append_log_are_independently_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let (hash, stale) = legacy_scala_case_clause_parse();
        for base_only in [true, false] {
            let path = tmp
                .path()
                .join(if base_only { "base.bin" } else { "append.bin" });
            seed_scala_version11_cache(&path, &hash, &stale);
            std::fs::remove_file(if base_only {
                log_path(&path)
            } else {
                path.clone()
            })
            .unwrap();
            assert!(
                ParsedCache::load(&path).get(&hash).is_none(),
                "version-11 facts must be rejected from {}",
                if base_only {
                    "the base"
                } else {
                    "the append log alone"
                }
            );
            let mut reader = ParsedCache::empty();
            reader.refresh(&path);
            assert!(
                reader.get(&hash).is_none(),
                "refresh must reject old facts too"
            );
        }
    }

    #[test]
    fn scala_case_clause_cache_upgrade_and_force_reindex_repair_stored_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let source_path = repo.join("Main.scala");
        std::fs::write(&source_path, SCALA_CASE_CLAUSE_SOURCE).unwrap();
        let (hash, stale) = legacy_scala_case_clause_parse();
        let db = tmp.path().join("graph.lbug");
        let path = crate::sidecar_path(&db, ".parsed_cache.bin");
        seed_scala_version11_cache(&path, &hash, &stale);
        let url = "https://example.test/scala-case-cache";
        let repo_uid = nestweaver_schema::repo_uid("review", url);
        let local_uid = nestweaver_schema::symbol_uid(&repo_uid, "Main.scala", "Local", 5);
        let file_uid = nestweaver_schema::file_uid(&repo_uid, "Main.scala");
        let index = |force| {
            crate::index::index_directory_with_options(
                &repo,
                &db,
                "review",
                url,
                "unchanged",
                force,
                None,
            )
            .unwrap();
        };
        let graph = |expect_local| {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            let symbols = store.list_all_symbols().unwrap();
            assert_eq!(symbols.len(), if expect_local { 4 } else { 3 });
            let locals: Vec<_> = symbols.iter().filter(|s| s.name == "Local").collect();
            assert_eq!(locals.len(), usize::from(expect_local));
            if expect_local {
                assert_eq!(locals[0].uid, local_uid);
                assert_eq!(locals[0].kind, SymbolKind::Class);
                assert_eq!(locals[0].file_path, "Main.scala");
                assert_eq!((locals[0].start_line, locals[0].end_line), (5, 5));
            }
            let edges = store.load_typed_edges().unwrap();
            let run_uid = nestweaver_schema::symbol_uid(&repo_uid, "Main.scala", "run", 3);
            let helper_uid = nestweaver_schema::symbol_uid(&repo_uid, "Main.scala", "helper", 2);
            assert!(
                edges
                    .iter()
                    .any(|e| e.0 == run_uid && e.1 == helper_uid && e.2 == "CALLS")
            );
            assert_eq!(
                edges
                    .iter()
                    .filter(|e| e.0 == file_uid && e.1 == local_uid && e.2 == "DEFINES")
                    .count(),
                usize::from(expect_local),
                "Local must have its exact file ownership edge only when present"
            );
            let mut symbols: Vec<_> = symbols.into_iter().map(|s| (s.uid, s.name)).collect();
            symbols.sort();
            let mut edges: Vec<_> = edges
                .into_iter()
                .map(|e| (e.0, e.1, e.2, e.3.to_bits(), e.4))
                .collect();
            edges.sort();
            (symbols, edges)
        };
        // No filemeta exists yet. A real NONFORCED index must reject the
        // nonempty v11 base/log and parse these unchanged bytes with 0.26.3.
        index(false);
        assert_eq!(
            std::fs::read_to_string(&source_path).unwrap(),
            SCALA_CASE_CLAUSE_SOURCE
        );
        let rewritten: ParsedCacheFile =
            rmp_serde::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten.version, CACHE_VERSION);
        assert!(
            rewritten.entries[&hash]
                .symbols
                .iter()
                .any(|s| s.name == "Local")
        );
        let expected = graph(true);
        const { assert!(crate::resolver_generation::RESOLVER_GENERATION >= 18) };
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            crate::resolver_generation::RESOLVER_GENERATION
        );
        index(false);
        assert_eq!(
            graph(true),
            expected,
            "warm same-source index keeps the new facts"
        );

        // Simulate a stored generation-17 graph: deleting only Local also
        // removes its incident edges while preserving Main/helper/run and
        // the filemeta hit. Cache invalidation alone is not graph migration.
        {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            let conn = store.begin_transaction().unwrap();
            {
                let mut statement = conn
                    .prepare("MATCH (s:Symbol {uid: $uid}) DETACH DELETE s")
                    .unwrap();
                conn.execute(&mut statement, vec![("uid", local_uid.clone().into())])
                    .unwrap();
            }
            store.commit_transaction(&conn).unwrap();
        }
        let mut generations = crate::resolver_generation::load(&db);
        generations.repos.insert(repo_uid.clone(), 17);
        std::fs::write(
            crate::sidecar_path(&db, crate::resolver_generation::RESOLVER_GENERATION_SIDECAR),
            serde_json::to_vec(&generations).unwrap(),
        )
        .unwrap();
        seed_scala_version11_cache(&path, &hash, &stale);
        let missing = graph(false);
        index(false);
        assert_eq!(
            graph(false),
            missing,
            "unchanged warm no-op must not claim a repair"
        );
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            17
        );
        assert_eq!(
            crate::resolver_generation::load(&db).stale_repos([repo_uid.as_str()]),
            vec![repo_uid.clone()],
            "the unchanged generation-17 graph must still be disclosed as stale"
        );
        index(true);
        assert_eq!(
            graph(true),
            expected,
            "force reindex restores exact Local symbol/edges"
        );
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            crate::resolver_generation::RESOLVER_GENERATION
        );
        assert!(
            crate::resolver_generation::load(&db)
                .stale_repos([repo_uid.as_str()])
                .is_empty(),
            "successful force reindex must clear generation staleness"
        );
        index(false);
        assert_eq!(
            graph(true),
            expected,
            "post-upgrade warm facts remain durable"
        );
    }

    #[test]
    fn go_initializer_scope_cache_upgrade_repairs_unchanged_graph_and_stays_durable() {
        use nestweaver_parser::ReferenceKind;

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::create_dir_all(repo.join("lib")).unwrap();
        std::fs::write(repo.join("go.mod"), "module example.test/scopes\n").unwrap();
        std::fs::write(repo.join("lib/lib.go"), "package lib\nfunc Ping() {}\n").unwrap();
        let source = "package app\nimport helper \"example.test/scopes/lib\"\nfunc Control() {\n helper.Ping()\n}\nfunc AfterIf() {\n if helper := 1; helper > 0 { _ = helper }\n helper.Ping()\n}\nfunc AfterSwitch() {\n switch helper := 1; helper { case 1: }\n helper.Ping()\n}\n";
        std::fs::write(repo.join("app/app.go"), source).unwrap();
        let parsed = nestweaver_parser::parse_source(Path::new("app/app.go"), source).unwrap();
        let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        let mut stale = CachedParseResult {
            symbols: parsed.symbols,
            references: parsed.references,
            type_bindings: parsed.type_bindings,
            partial_parse_reason: parsed.partial_parse_reason,
        };
        // Version 10 assigned each initializer its enclosing function block.
        // Keep the same source hash and all other facts: only its lifetime is old.
        let mut old_bindings = 0;
        for reference in &mut stale.references {
            if reference.kind != ReferenceKind::LocalBinding || reference.name != "helper" {
                continue;
            }
            let scope = reference.scope.as_mut().unwrap();
            let function_start = source[..scope.position].rfind("func ").unwrap();
            let body_start = function_start + source[function_start..].find('{').unwrap();
            let body_end = function_start + source[function_start..].find("\n}").unwrap() + 2;
            assert!(
                scope.end < body_end,
                "fresh initializer must end before the function"
            );
            scope.start = body_start;
            scope.end = body_end;
            old_bindings += 1;
        }
        assert_eq!(old_bindings, 2);
        let db = tmp.path().join("graph.lbug");
        let path = crate::sidecar_path(&db, ".parsed_cache.bin");
        let seed_old_cache = || {
            let file = ParsedCacheFile {
                version: 10,
                entries: HashMap::from([(hash.clone(), stale.clone())]),
            };
            std::fs::write(&path, rmp_serde::to_vec_named(&file).unwrap()).unwrap();
            let record = LogRecord {
                version: 10,
                hash: std::borrow::Cow::Borrowed(&hash),
                entry: std::borrow::Cow::Borrowed(&stale),
            };
            let encoded = rmp_serde::to_vec_named(&record).unwrap();
            let mut log = (encoded.len() as u32).to_le_bytes().to_vec();
            log.extend(encoded);
            std::fs::write(log_path(&path), log).unwrap();
        };
        seed_old_cache();
        assert!(
            ParsedCache::load(&path).get(&hash).is_none(),
            "neither the base nor append log may restore version-10 Go scope facts"
        );

        let url = "https://example.test/go-scope-cache";
        let repo_uid = nestweaver_schema::repo_uid("review", url);
        let index = |force| {
            crate::index::index_directory_with_options(
                &repo,
                &db,
                "review",
                url,
                "unchanged",
                force,
                None,
            )
            .unwrap();
        };
        let graph = || {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            let symbols = store.list_all_symbols().unwrap();
            let ping = symbols
                .iter()
                .find(|symbol| symbol.name == "Ping" && symbol.file_path == "lib/lib.go")
                .unwrap();
            let edges = store.load_typed_edges().unwrap();
            for name in ["Control", "AfterIf", "AfterSwitch"] {
                let caller = symbols.iter().find(|symbol| symbol.name == name).unwrap();
                assert!(
                    edges.iter().any(|edge| edge.0 == caller.uid
                        && edge.1 == ping.uid
                        && edge.2 == "CALLS"),
                    "missing exact {name} -> lib.Ping edge"
                );
            }
            let mut normalized: Vec<_> = edges
                .into_iter()
                .map(|edge| (edge.0, edge.1, edge.2, edge.3.to_bits(), edge.4))
                .collect();
            normalized.sort();
            normalized
        };
        // The actual nonforced index must reparse the unchanged content hash.
        index(false);
        assert_eq!(
            std::fs::read_to_string(repo.join("app/app.go")).unwrap(),
            source
        );
        let rewritten: ParsedCacheFile =
            rmp_serde::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten.version, CACHE_VERSION);
        for reference in &rewritten.entries[&hash].references {
            if reference.kind == ReferenceKind::LocalBinding && reference.name == "helper" {
                let scope = reference.scope.unwrap();
                let after_call = source[scope.initialized_at..]
                    .find("helper.Ping()")
                    .unwrap()
                    + scope.initialized_at;
                assert!(
                    scope.end <= after_call,
                    "cached lifetime must end before the later call"
                );
            }
        }
        let expected = graph();
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            crate::resolver_generation::RESOLVER_GENERATION
        );
        index(false);
        assert_eq!(
            graph(),
            expected,
            "same-source no-op must preserve repaired edges"
        );
        // A warm filemeta hit need not reparse automatically: rejecting a parse
        // cache is not a substitute for the documented force-reindex upgrade.
        // It must not resurrect old facts or disturb this already-correct graph.
        let filemeta = crate::sidecar_path(&db, ".filemeta.json");
        let before_meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&filemeta).unwrap()).unwrap();
        seed_old_cache();
        assert!(ParsedCache::load(&path).get(&hash).is_none());
        index(false);
        let after_meta: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&filemeta).unwrap()).unwrap();
        assert_eq!(
            after_meta, before_meta,
            "warm no-op keeps unchanged file metadata"
        );
        assert_eq!(
            graph(),
            expected,
            "rejected old cache must not damage warm graph"
        );
        if let Some(cached) = ParsedCache::load(&path).get(&hash) {
            for reference in &cached.references {
                if reference.kind == ReferenceKind::LocalBinding && reference.name == "helper" {
                    let scope = reference.scope.unwrap();
                    let after_call = source[scope.initialized_at..]
                        .find("helper.Ping()")
                        .unwrap()
                        + scope.initialized_at;
                    assert!(
                        scope.end <= after_call,
                        "warm index must not restore old lifetimes"
                    );
                }
            }
        }

        // Model an already stored generation-16 graph with missing caller edges.
        {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            store
                .delete_resolved_edges_for_file(&repo_uid, "app/app.go")
                .unwrap();
        }
        let mut generations = crate::resolver_generation::load(&db);
        generations.repos.insert(repo_uid.clone(), 16);
        std::fs::write(
            crate::sidecar_path(&db, crate::resolver_generation::RESOLVER_GENERATION_SIDECAR),
            serde_json::to_vec(&generations).unwrap(),
        )
        .unwrap();
        assert_eq!(
            generations.stale_repos([repo_uid.as_str()]),
            vec![repo_uid.clone()]
        );
        index(false);
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            16,
            "a nonforced unchanged run cannot claim an old graph was repaired"
        );
        index(true);
        assert_eq!(
            graph(),
            expected,
            "force index must repair old stored graph edges"
        );
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            crate::resolver_generation::RESOLVER_GENERATION
        );
        index(false);
        assert_eq!(graph(), expected, "post-repair no-op must remain durable");
    }

    #[test]
    fn go_initializer_scope_real_git_incremental_rebuilds_calls_and_noop_preserves_them() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::create_dir_all(repo.join("lib")).unwrap();
        let empty_git = tmp.path().join("empty-git");
        std::fs::create_dir(&empty_git).unwrap();
        let empty_config = tmp.path().join("empty-gitconfig");
        std::fs::write(&empty_config, "").unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &empty_config)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_CONFIG_COUNT")
                .args(["-c", "commit.gpgSign=false", "-c", "user.name=Fixture"])
                .args(["-c", "user.email=fixture@example.invalid", "-c"])
                .arg(format!("core.hooksPath={}", empty_git.display()))
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        std::fs::write(repo.join("go.mod"), "module example.test/scopes\n").unwrap();
        std::fs::write(repo.join("lib/lib.go"), "package lib\nfunc Ping() {}\n").unwrap();
        let app = repo.join("app/app.go");
        std::fs::write(&app, "package app\nimport helper \"example.test/scopes/lib\"\nfunc IfRun() { helper.Ping() }\nfunc SwitchRun() { helper.Ping() }\n").unwrap();
        git(&["init", "-q", "--template", empty_git.to_str().unwrap()]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "ordinary Go callers"]);
        let initial_sha = git(&["rev-parse", "HEAD"]);
        let db = tmp.path().join("graph.lbug");
        let url = "https://example.test/go-scope-git";
        crate::index::index_directory_with_options(
            &repo,
            &db,
            "review",
            url,
            &initial_sha,
            true,
            None,
        )
        .unwrap();
        let graph = || {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            let symbols = store.list_all_symbols().unwrap();
            let ping = symbols
                .iter()
                .find(|s| s.name == "Ping" && s.file_path == "lib/lib.go")
                .unwrap();
            let edges = store.load_typed_edges().unwrap();
            let callers: Vec<_> = ["IfRun", "SwitchRun"]
                .into_iter()
                .map(|name| {
                    let caller = symbols
                        .iter()
                        .find(|s| s.name == name && s.file_path == "app/app.go")
                        .unwrap();
                    assert!(
                        edges
                            .iter()
                            .any(|e| e.0 == caller.uid && e.1 == ping.uid && e.2 == "CALLS"),
                        "missing exact {name} -> Ping edge"
                    );
                    caller.uid.clone()
                })
                .collect();
            let mut edges: Vec<_> = edges
                .into_iter()
                .map(|e| (e.0, e.1, e.2, e.3.to_bits(), e.4))
                .collect();
            edges.sort();
            (callers, edges)
        };
        let before = graph();
        let unchanged_lib = std::fs::read(repo.join("lib/lib.go")).unwrap();
        std::fs::write(&app, "\npackage app\nimport helper \"example.test/scopes/lib\"\nfunc IfRun() { if helper := 1; helper > 0 { _ = helper }; helper.Ping() }\nfunc SwitchRun() { switch helper := 1; helper { case 1: _ = helper }; helper.Ping() }\n").unwrap();
        git(&["add", "-A"]);
        git(&[
            "commit",
            "-q",
            "-m",
            "statement initializers before package calls",
        ]);
        assert_ne!(git(&["rev-parse", "HEAD"]), initial_sha);
        let changed = crate::index::incremental_index(&repo, &db, "review", url).unwrap();
        assert!(
            !changed.fell_back_to_full,
            "must exercise actual Git-diff incremental indexing"
        );
        assert_eq!(changed.files_modified, 1);
        assert_eq!(
            std::fs::read(repo.join("lib/lib.go")).unwrap(),
            unchanged_lib
        );
        let repaired = graph();
        assert_ne!(repaired.0, before.0, "actual edit must replace caller UIDs");
        let noop = crate::index::incremental_index(&repo, &db, "review", url).unwrap();
        assert!(!noop.fell_back_to_full);
        assert_eq!(noop.files_modified, 0);
        assert_eq!(noop.files_added, 0);
        assert_eq!(
            graph(),
            repaired,
            "same-SHA incremental no-op preserves exact repaired graph"
        );
    }

    #[test]
    fn old_import_receiver_parse_cache_is_rejected_and_reparsed() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let source = "function helper() {}\nconst work = async function() { helper(); };\nmodule.exports.work = work;\n";
        std::fs::write(repo.join("main.js"), source).unwrap();
        let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        let db = tmp.path().join("graph.lbug");
        let index = |database: &Path| {
            crate::index::index_directory_with_options(
                &repo,
                database,
                "review",
                "file:///review/cache",
                "unchanged",
                true,
                None,
            )
            .unwrap();
        };
        index(&db);
        let path = crate::sidecar_path(&db, ".parsed_cache.bin");
        assert!(ParsedCache::load(&path).get(&hash).is_some());
        let mut stale = sample_result();
        stale.symbols[0].name = "old_proxy".into();
        let file = ParsedCacheFile {
            version: 4,
            entries: HashMap::from([(hash.clone(), stale.clone())]),
        };
        std::fs::write(&path, rmp_serde::to_vec_named(&file).unwrap()).unwrap();
        let decoded: ParsedCacheFile =
            rmp_serde::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(decoded.version, 4);
        assert_eq!(decoded.entries[&hash].symbols[0].name, "old_proxy");
        let record = LogRecord {
            version: 4,
            hash: std::borrow::Cow::Borrowed(&hash),
            entry: std::borrow::Cow::Borrowed(&stale),
        };
        let encoded = rmp_serde::to_vec_named(&record).unwrap();
        let mut log = (encoded.len() as u32).to_le_bytes().to_vec();
        log.extend(encoded);
        std::fs::write(log_path(&path), log).unwrap();
        assert!(
            ParsedCache::load(&path).get(&hash).is_none(),
            "previous parser semantics must be rejected before indexing"
        );
        // Run the real index pipeline with identical source bytes, not a test
        // reconstruction of its cache-miss branch.
        index(&db);
        assert_eq!(
            std::fs::read_to_string(repo.join("main.js")).unwrap(),
            source
        );
        let rewritten: ParsedCacheFile =
            rmp_serde::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(rewritten.version, CACHE_VERSION);
        let cached = rewritten.entries.get(&hash).unwrap();
        assert!(
            !cached
                .symbols
                .iter()
                .any(|symbol| symbol.name == "old_proxy")
        );
        assert!(
            cached
                .symbols
                .iter()
                .any(|symbol| symbol.name == "work" && symbol.kind == SymbolKind::Function)
        );
        let graph = |database: &Path| {
            let store = nestweaver_store::GraphStore::open(database).unwrap();
            let symbols = store.list_all_symbols().unwrap();
            let work = symbols.iter().find(|symbol| symbol.name == "work").unwrap();
            let helper = symbols
                .iter()
                .find(|symbol| symbol.name == "helper")
                .unwrap();
            let edges = store.load_typed_edges().unwrap();
            assert!(
                edges
                    .iter()
                    .any(|edge| edge.0 == work.uid && edge.1 == helper.uid && edge.2 == "CALLS")
            );
            let mut normalized: Vec<_> = edges
                .into_iter()
                .map(|edge| (edge.0, edge.1, edge.2, edge.3.to_bits(), edge.4))
                .collect();
            normalized.sort();
            normalized
        };
        let fresh = tmp.path().join("fresh.lbug");
        index(&fresh);
        assert_eq!(graph(&db), graph(&fresh));
    }

    #[test]
    fn scala_0269_rejects_version16_base_and_log_facts() {
        let source = "object Legacy {\n def given(): Int = 1\n def enum(): Int = 2\n def run(): Int = given() + enum()\n}\n";
        let fresh = nestweaver_parser::parse_source(Path::new("Legacy.scala"), source).unwrap();
        assert!(!fresh.has_syntax_errors);
        let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        let mut stale = CachedParseResult {
            symbols: fresh.symbols.clone(),
            references: fresh.references.clone(),
            type_bindings: fresh.type_bindings.clone(),
            partial_parse_reason: fresh.partial_parse_reason.clone(),
        };
        // The previous grammar fails to recognize the Scala 2 keyword names.
        // Preserve unrelated facts under the same content key, so this tests
        // rejection of a real cache hit rather than an empty-cache miss.
        stale
            .symbols
            .retain(|s| s.name != "given" && s.name != "enum");
        stale
            .references
            .retain(|r| r.name != "given" && r.name != "enum");
        stale
            .type_bindings
            .retain(|b| b.var_name != "given" && b.var_name != "enum");
        for base in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("scala.parsed_cache.bin");
            if base {
                let old = ParsedCacheFile {
                    version: 16,
                    entries: HashMap::from([(hash.clone(), stale.clone())]),
                };
                std::fs::write(&path, rmp_serde::to_vec_named(&old).unwrap()).unwrap();
            } else {
                let old = LogRecord {
                    version: 16,
                    hash: std::borrow::Cow::Borrowed(&hash),
                    entry: std::borrow::Cow::Borrowed(&stale),
                };
                let encoded = rmp_serde::to_vec_named(&old).unwrap();
                let mut bytes = (encoded.len() as u32).to_le_bytes().to_vec();
                bytes.extend(encoded);
                std::fs::write(log_path(&path), bytes).unwrap();
            }
            assert!(ParsedCache::load(&path).get(&hash).is_none());
            let mut reader = ParsedCache::empty();
            reader.refresh(&path);
            assert!(reader.get(&hash).is_none());
            reader.insert(
                hash.clone(),
                CachedParseResult {
                    symbols: fresh.symbols.clone(),
                    references: fresh.references.clone(),
                    type_bindings: fresh.type_bindings.clone(),
                    partial_parse_reason: fresh.partial_parse_reason.clone(),
                },
            );
            reader.save(&path).unwrap();
            let warm = ParsedCache::load(&path);
            for name in ["given", "enum"] {
                assert!(
                    warm.get(&hash)
                        .unwrap()
                        .symbols
                        .iter()
                        .any(|s| s.name == name)
                );
                assert!(
                    warm.get(&hash)
                        .unwrap()
                        .references
                        .iter()
                        .any(|r| r.name == name)
                );
            }
        }
        const { assert!(crate::resolver_generation::RESOLVER_GENERATION >= 23) };
    }

    #[test]
    fn scala_0269_force_reindex_repairs_generation22_graph() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let source = "object Legacy {\n def given(): Int = 1\n def enum(): Int = 2\n def run(): Int = given() + enum()\n}\n";
        std::fs::write(repo.join("Legacy.scala"), source).unwrap();
        let db = tmp.path().join("graph.lbug");
        let url = "https://example.test/scala-keyword-cache";
        let repo_uid = nestweaver_schema::repo_uid("review", url);
        let index = |force| {
            crate::index::index_directory_with_options(
                &repo,
                &db,
                "review",
                url,
                "unchanged",
                force,
                None,
            )
            .unwrap();
        };
        let graph = || {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            let mut names: Vec<_> = store
                .list_all_symbols()
                .unwrap()
                .into_iter()
                .map(|s| (s.uid, s.name, s.start_line, s.end_line))
                .collect();
            names.sort();
            let mut calls: Vec<_> = store
                .load_typed_edges()
                .unwrap()
                .into_iter()
                .filter(|e| e.2 == "CALLS")
                .map(|e| (e.0, e.1))
                .collect();
            calls.sort();
            (names, calls)
        };
        index(false);
        let expected = graph();
        let run = nestweaver_schema::symbol_uid(&repo_uid, "Legacy.scala", "run", 4);
        for (name, line) in [("given", 2), ("enum", 3)] {
            let uid = nestweaver_schema::symbol_uid(&repo_uid, "Legacy.scala", name, line);
            assert!(
                expected
                    .0
                    .iter()
                    .any(|s| s.0 == uid && s.2 == line && s.3 == line)
            );
            assert!(expected.1.contains(&(run.clone(), uid)));
        }
        // Model the measured 0.26.3 graph: Legacy/run survive, while both
        // keyword-named functions and their incoming calls are absent. Keep
        // filemeta warm to prove a no-op index cannot repair persisted facts.
        {
            let store = nestweaver_store::GraphStore::open(&db).unwrap();
            let conn = store.begin_transaction().unwrap();
            for (name, line) in [("given", 2), ("enum", 3)] {
                let uid = nestweaver_schema::symbol_uid(&repo_uid, "Legacy.scala", name, line);
                let mut stmt = conn
                    .prepare("MATCH (s:Symbol {uid: $uid}) DETACH DELETE s")
                    .unwrap();
                conn.execute(&mut stmt, vec![("uid", uid.into())]).unwrap();
            }
            store.commit_transaction(&conn).unwrap();
        }
        let mut generations = crate::resolver_generation::load(&db);
        generations.repos.insert(repo_uid.clone(), 22);
        std::fs::write(
            crate::sidecar_path(&db, crate::resolver_generation::RESOLVER_GENERATION_SIDECAR),
            serde_json::to_vec(&generations).unwrap(),
        )
        .unwrap();
        let stale = graph();
        assert_ne!(stale, expected);
        index(false);
        assert_eq!(graph(), stale);
        assert_eq!(
            crate::resolver_generation::load(&db).stale_repos([repo_uid.as_str()]),
            vec![repo_uid.clone()]
        );
        index(true);
        assert_eq!(graph(), expected);
        assert_eq!(
            crate::resolver_generation::load(&db).generation_for(&repo_uid),
            crate::resolver_generation::RESOLVER_GENERATION
        );
        index(false);
        assert_eq!(
            graph(),
            expected,
            "warm unchanged index preserves repaired graph"
        );
    }

    #[test]
    fn version_mismatch_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.parsed_cache.bin");

        // Write a cache with a different version
        let file = ParsedCacheFile {
            version: 999,
            entries: HashMap::new(),
        };
        let data = rmp_serde::to_vec(&file).unwrap();
        std::fs::write(&path, data).unwrap();

        let cache = ParsedCache::load(&path);
        assert!(cache.is_empty());
    }

    #[test]
    fn php_pre_namespace_version12_base_and_log_are_rejected() {
        let source = "<?php\nnamespace App;\nfunction run() { helper(); }\n";
        let parsed = nestweaver_parser::parse_source(Path::new("app.php"), source).unwrap();
        let hash = blake3::hash(source.as_bytes()).to_hex().to_string();
        let stale = CachedParseResult {
            symbols: parsed
                .symbols
                .into_iter()
                .map(|mut symbol| {
                    symbol.scope_chain = None;
                    symbol
                })
                .collect(),
            references: parsed
                .references
                .into_iter()
                .filter(|r| {
                    !matches!(
                        r.kind,
                        nestweaver_parser::ReferenceKind::PhpNamespace
                            | nestweaver_parser::ReferenceKind::PhpFunctionImport
                            | nestweaver_parser::ReferenceKind::PhpNamespaceAlias
                            | nestweaver_parser::ReferenceKind::PhpFunctionCall
                            | nestweaver_parser::ReferenceKind::PhpStaticCall
                            | nestweaver_parser::ReferenceKind::PhpClassDefinition
                    )
                })
                .map(|mut reference| {
                    reference.scope = None;
                    reference
                })
                .collect(),
            type_bindings: parsed.type_bindings,
            partial_parse_reason: parsed.partial_parse_reason,
        };
        for base in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("php.parsed_cache.bin");
            if base {
                let file = ParsedCacheFile {
                    version: 12,
                    entries: HashMap::from([(hash.clone(), stale.clone())]),
                };
                std::fs::write(&path, rmp_serde::to_vec_named(&file).unwrap()).unwrap();
            } else {
                let entry = LogRecord {
                    version: 12,
                    hash: std::borrow::Cow::Borrowed(&hash),
                    entry: std::borrow::Cow::Borrowed(&stale),
                };
                let bytes = rmp_serde::to_vec_named(&entry).unwrap();
                let mut file = std::fs::File::create(log_path(&path)).unwrap();
                file.write_all(&(bytes.len() as u32).to_le_bytes()).unwrap();
                file.write_all(&bytes).unwrap();
            }
            let mut cache = ParsedCache::load(&path);
            assert!(
                cache.get(&hash).is_none(),
                "legacy PHP facts from base={base} must not survive same-source upgrade"
            );
            cache.refresh(&path);
            assert!(cache.get(&hash).is_none());
        }
    }

    /// nw-688: a parse cached before the test-title change (version 1, where
    /// `describe('getTier')` parsed to a Function `getTier`) must not be
    /// reused by an incremental index of the unchanged file.
    #[test]
    fn a_pre_nw_688_parse_is_not_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.parsed_cache.bin");
        let mut stale = sample_result();
        stale.symbols[0].name = "getTier".into();
        let file = ParsedCacheFile {
            version: 1,
            entries: HashMap::from([("hash1".to_string(), stale)]),
        };
        std::fs::write(&path, rmp_serde::to_vec(&file).unwrap()).unwrap();

        let cache = ParsedCache::load(&path);
        assert!(cache.get("hash1").is_none(), "a version-1 parse was reused");
    }

    #[test]
    fn corrupt_file_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.parsed_cache.bin");

        std::fs::write(&path, b"not valid msgpack").unwrap();

        let cache = ParsedCache::load(&path);
        assert!(cache.is_empty());
    }

    #[test]
    fn missing_file_returns_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nonexistent.bin");

        let cache = ParsedCache::load(&path);
        assert!(cache.is_empty());
    }

    /// Two writers that loaded the same cache must not lose each other's
    /// entries: a full save merges what another writer put on disk since
    /// (its full save, or a log append), in either order.
    #[test]
    fn interleaved_writers_keep_each_others_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("g.parsed_cache.bin");
        let mut seed = ParsedCache::load(&path);
        seed.insert("old".into(), sample_result());
        seed.save(&path).unwrap();

        // Writer A (a full index) and writer B (another full index) both
        // load, then save in turn.
        let mut a = ParsedCache::load(&path);
        let mut b = ParsedCache::load(&path);
        b.insert("from-b".into(), sample_result());
        b.save(&path).unwrap();
        a.insert("from-a".into(), sample_result());
        a.save(&path).unwrap();
        let merged = ParsedCache::load(&path);
        for hash in ["old", "from-a", "from-b"] {
            assert!(merged.get(hash).is_some(), "{hash} lost");
        }

        // A log append (the whole-graph pass, a watcher batch) between
        // another writer's load and its full save survives the save.
        let mut c = ParsedCache::load(&path);
        let appended = sample_result();
        append_entries(&path, [("appended", &appended)]);
        c.insert("from-c".into(), sample_result());
        c.save(&path).unwrap();
        let merged = ParsedCache::load(&path);
        for hash in ["old", "from-a", "from-b", "appended", "from-c"] {
            assert!(merged.get(hash).is_some(), "{hash} lost");
        }
        assert!(!log_path(&path).exists(), "a full save folds in the log");
    }

    /// An entry this writer evicted is not resurrected by the merge.
    #[test]
    fn a_save_keeps_its_own_evictions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("g.parsed_cache.bin");
        let mut seed = ParsedCache::load(&path);
        seed.insert("dead".into(), sample_result());
        seed.insert("live".into(), sample_result());
        seed.save(&path).unwrap();
        let mut cache = ParsedCache::load(&path);
        append_entries(&path, [("other", &sample_result())]);
        // Another writer replaces the base meanwhile, still holding "dead".
        let mut rival = ParsedCache::load(&path);
        rival.insert("rival".into(), sample_result());
        rival.save(&path).unwrap();
        cache.retain_hashes(&HashSet::from(["live".to_string()]));
        cache.save(&path).unwrap();
        let saved = ParsedCache::load(&path);
        assert!(saved.get("dead").is_none(), "an eviction was undone");
        for hash in ["live", "other", "rival"] {
            assert!(saved.get(hash).is_some(), "{hash} lost");
        }
    }

    /// A long-lived cache reads only what was appended since; a torn tail is
    /// cut before the next append, so later records stay readable.
    #[test]
    fn refresh_reads_appends_and_a_torn_tail_is_cut() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("g.parsed_cache.bin");
        let mut seed = ParsedCache::load(&path);
        seed.insert("base".into(), sample_result());
        seed.save(&path).unwrap();
        let mut cache = ParsedCache::load(&path);
        append_entries(&path, [("one", &sample_result())]);
        cache.refresh(&path);
        assert!(cache.get("one").is_some());

        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(log_path(&path))
            .unwrap();
        log.write_all(&[7, 0, 0, 0, 1, 2]).unwrap();
        drop(log);
        // A torn tail is a crash: the next append is a new process.
        forget_log_length(&path);
        append_entries(&path, [("two", &sample_result())]);
        let loaded = ParsedCache::load(&path);
        for hash in ["base", "one", "two"] {
            assert!(loaded.get(hash).is_some(), "{hash} unreadable");
        }
        cache.refresh(&path);
        assert!(cache.get("two").is_some());
    }

    /// Debug builds catch a second writer: the log changed behind this
    /// process's last append.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "changed outside this process")]
    fn a_second_log_writer_trips_the_debug_assertion() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("g.parsed_cache.bin");
        append_entries(&path, [("one", &sample_result())]);
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(log_path(&path))
            .unwrap();
        log.write_all(&[0, 0, 0, 0]).unwrap();
        drop(log);
        append_entries(&path, [("two", &sample_result())]);
    }
}
