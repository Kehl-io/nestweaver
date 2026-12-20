//! Schema extension sidecar store.
//!
//! `InstanceConfig` allows users to declare custom node properties via
//! `[schema_extensions]`. This module provides a lightweight JSON sidecar
//! (`<db>.extensions.json`) that stores and queries those properties without
//! requiring schema migrations in the LadybugDB graph.
//!
//! ## Format
//!
//! ```json
//! {
//!   "sym:repo:...:abc:42": { "team_owner": "platform", "deprecated": true },
//!   "sym:repo:...:def:7":  { "team_owner": "infra" }
//! }
//! ```
//!
//! Each top-level key is a node UID; the value is a map of property name →
//! `serde_json::Value`. Any JSON value is valid (string, number, boolean, etc.).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// In-memory extension store: node UID → property map.
pub type ExtensionStore = HashMap<String, HashMap<String, serde_json::Value>>;

const INSTANCE_MIGRATION_VERSION: u32 = 5;
const EXTENSION_HANDOFF_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum InstanceMigrationPhase {
    Prepared,
    GraphApplied,
    Reconciled,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalUidRemap {
    source_uid: String,
    destination_uid: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum JournalHandoffIdentity {
    File {
        destination_repo_uid: String,
        path: String,
    },
    Service {
        destination_repo_uid: String,
        name: String,
    },
    Symbol {
        destination_repo_uid: String,
        canonical_id: Option<String>,
        file_path: String,
        name: String,
        kind_name: String,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalHandoff {
    source_uid: String,
    predicted_destination_uid: String,
    identity: JournalHandoffIdentity,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalRepoRecovery {
    source_uid: String,
    destination_uid: String,
    url: String,
    staleness_commits_behind: u32,
    name: Option<String>,
    root_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalVaultRecovery {
    source_uid: String,
    destination_uid: String,
    name: String,
    root_path: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
struct JournalProjectRecovery {
    source_uid: String,
    destination_uid: String,
    name: String,
    summary: Option<String>,
}

/// Exact post-graph reconciliation inputs captured before an instance merge.
///
/// Repo UIDs are the source graph/sidecar scopes that must be purged from
/// `.filemeta` and `.resolution_deps`. Search reconciliation is selected from
/// the source vault projection before graph mutation, so a post-crash retry
/// never has to infer it from an already-mutated graph.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceMigrationFinalizerPlan {
    pub repo_uids: Vec<String>,
    pub search_reconciliation_required: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct InstanceExtensionMigrationJournal {
    version: u32,
    phase: InstanceMigrationPhase,
    operation_id: String,
    plan_fingerprint: String,
    from_id: String,
    to_id: String,
    mappings: Vec<JournalUidRemap>,
    handoffs: Vec<JournalHandoff>,
    repo_recoveries: Vec<JournalRepoRecovery>,
    vault_recoveries: Vec<JournalVaultRecovery>,
    project_recoveries: Vec<JournalProjectRecovery>,
    finalizers: InstanceMigrationFinalizerPlan,
    extension_metadata_required: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingExtensionHandoff {
    operation_id: String,
    activation_generation: u64,
    source_uid: String,
    predicted_destination_uid: String,
    identity: JournalHandoffIdentity,
    properties: BTreeMap<String, serde_json::Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ExtensionHandoffJournal {
    version: u32,
    fingerprint: String,
    entries: Vec<PendingExtensionHandoff>,
}

/// Durable three-phase instance migration prepared before graph mutation.
/// The journal is intentionally opaque to callers: completion must use
/// [`finalize_instance_extension_migration`] so source extension keys are
/// removed only after graph and derived-state reconciliation are durable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceExtensionMigration {
    journal: Option<InstanceExtensionMigrationJournal>,
}

impl InstanceExtensionMigration {
    pub fn is_active(&self) -> bool {
        self.journal.is_some()
    }

    pub fn from_id(&self) -> Option<&str> {
        self.journal
            .as_ref()
            .map(|journal| journal.from_id.as_str())
    }

    pub fn to_id(&self) -> Option<&str> {
        self.journal.as_ref().map(|journal| journal.to_id.as_str())
    }

    pub fn graph_applied(&self) -> bool {
        self.journal.as_ref().is_some_and(|journal| {
            matches!(
                journal.phase,
                InstanceMigrationPhase::GraphApplied | InstanceMigrationPhase::Reconciled
            )
        })
    }

    pub fn reconciled(&self) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|journal| journal.phase == InstanceMigrationPhase::Reconciled)
    }

    pub fn finalizer_repo_uids(&self) -> &[String] {
        self.journal
            .as_ref()
            .map(|journal| journal.finalizers.repo_uids.as_slice())
            .unwrap_or_default()
    }

    pub fn search_reconciliation_required(&self) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|journal| journal.finalizers.search_reconciliation_required)
    }

    pub fn uid_remaps(&self) -> Vec<nestweaver_store::InstanceUidRemap> {
        self.journal
            .as_ref()
            .map(|journal| {
                journal
                    .mappings
                    .iter()
                    .map(|mapping| nestweaver_store::InstanceUidRemap {
                        source_uid: mapping.source_uid.clone(),
                        destination_uid: mapping.destination_uid.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn repo_recoveries(&self) -> Vec<nestweaver_store::InstanceRepoRecovery> {
        self.journal
            .as_ref()
            .map(|journal| {
                journal
                    .repo_recoveries
                    .iter()
                    .map(|recovery| nestweaver_store::InstanceRepoRecovery {
                        source_uid: recovery.source_uid.clone(),
                        destination_uid: recovery.destination_uid.clone(),
                        url: recovery.url.clone(),
                        staleness_commits_behind: recovery.staleness_commits_behind,
                        name: recovery.name.clone(),
                        root_path: recovery.root_path.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn vault_recoveries(&self) -> Vec<nestweaver_store::InstanceVaultRecovery> {
        self.journal
            .as_ref()
            .map(|journal| {
                journal
                    .vault_recoveries
                    .iter()
                    .map(|recovery| nestweaver_store::InstanceVaultRecovery {
                        source_uid: recovery.source_uid.clone(),
                        destination_uid: recovery.destination_uid.clone(),
                        name: recovery.name.clone(),
                        root_path: recovery.root_path.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn project_recoveries(&self) -> Vec<nestweaver_store::InstanceProjectRecovery> {
        self.journal
            .as_ref()
            .map(|journal| {
                journal
                    .project_recoveries
                    .iter()
                    .map(|recovery| nestweaver_store::InstanceProjectRecovery {
                        source_uid: recovery.source_uid.clone(),
                        destination_uid: recovery.destination_uid.clone(),
                        name: recovery.name.clone(),
                        summary: recovery.summary.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Load the extension sidecar for a database at `db_path`.
///
/// Returns an empty map when the sidecar does not exist or cannot be parsed,
/// so callers can treat it as a non-fatal missing-data case.
pub fn load_extensions(db_path: &Path) -> ExtensionStore {
    let path = sidecar_path(db_path);
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Persist the extension store as the sidecar file for `db_path`.
///
/// Uses a write-then-rename pattern so readers never observe a partial file.
pub fn save_extensions(db_path: &Path, store: &ExtensionStore) -> Result<(), anyhow::Error> {
    let path = sidecar_path(db_path);
    write_extension_store_durable(&path, store)
}

/// Load the extension sidecar for `db_path`, surfacing read and parse errors.
///
/// nw-257: the auditing commands must not use [`load_extensions`], which folds
/// a corrupt or unreadable sidecar into an empty map. A command whose whole
/// purpose is to report what is annotated cannot answer "0 annotated node(s)"
/// and exit 0 when the truth is that it could not read the file.
///
/// A sidecar that simply does not exist is still not an error — nothing has
/// been annotated yet — so that case returns an empty store.
pub fn load_extensions_checked(db_path: &Path) -> Result<ExtensionStore, anyhow::Error> {
    Ok(load_extensions_strict(&sidecar_path(db_path))?.unwrap_or_default())
}

fn load_extensions_strict(path: &Path) -> Result<Option<ExtensionStore>, anyhow::Error> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "read extension sidecar {}: {error}",
                path.display()
            ));
        }
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|error| anyhow::anyhow!("parse extension sidecar {}: {error}", path.display()))
}

fn write_extension_store_durable(path: &Path, store: &ExtensionStore) -> Result<(), anyhow::Error> {
    let json = serialize_extension_store(store)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(path, |file| file.write_all(&json))
        .map_err(|error| {
            anyhow::anyhow!(
                "durably replace extension sidecar {}: {error}",
                path.display()
            )
        })
}

fn instance_extension_migration_journal_path(db_path: &Path) -> std::path::PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".extensions.migration.json");
    std::path::PathBuf::from(path)
}

fn extension_handoff_journal_path(db_path: &Path) -> std::path::PathBuf {
    let mut path = db_path.as_os_str().to_owned();
    path.push(".extensions.handoff.json");
    std::path::PathBuf::from(path)
}

fn handoff_fingerprint(entries: &[PendingExtensionHandoff]) -> Result<String, anyhow::Error> {
    let payload = serde_json::to_vec(&(EXTENSION_HANDOFF_VERSION, entries))?;
    let digest = Sha256::digest(payload);
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut fingerprint, "{byte:02x}")?;
    }
    Ok(fingerprint)
}

fn load_extension_handoff_journal(
    path: &Path,
) -> Result<Option<ExtensionHandoffJournal>, anyhow::Error> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => anyhow::bail!("read extension handoff journal {}: {error}", path.display()),
    };
    let journal: ExtensionHandoffJournal = serde_json::from_str(&content).map_err(|error| {
        anyhow::anyhow!(
            "parse extension handoff journal {}: {error}",
            path.display()
        )
    })?;
    if journal.version != EXTENSION_HANDOFF_VERSION {
        anyhow::bail!(
            "unsupported extension handoff journal version {}",
            journal.version
        );
    }
    let mut prior: Option<(&str, &str)> = None;
    for entry in &journal.entries {
        let key = (entry.operation_id.as_str(), entry.source_uid.as_str());
        if prior.is_some_and(|previous| previous >= key) {
            anyhow::bail!("extension handoff entries are not strictly sorted");
        }
        prior = Some(key);
    }
    if journal.fingerprint != handoff_fingerprint(&journal.entries)? {
        anyhow::bail!("extension handoff journal fingerprint mismatch");
    }
    Ok(Some(journal))
}

fn write_extension_handoff_journal(
    path: &Path,
    entries: Vec<PendingExtensionHandoff>,
) -> Result<(), anyhow::Error> {
    let journal = ExtensionHandoffJournal {
        version: EXTENSION_HANDOFF_VERSION,
        fingerprint: handoff_fingerprint(&entries)?,
        entries,
    };
    // Compact for the same reason as the sidecar: the entries carry values.
    let json = serde_json::to_vec(&journal)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(path, |file| file.write_all(&json))
        .map_err(|error| {
            anyhow::anyhow!(
                "durably replace extension handoff journal {}: {error}",
                path.display()
            )
        })
}

fn load_instance_extension_migration_journal(
    path: &Path,
) -> Result<Option<InstanceExtensionMigrationJournal>, anyhow::Error> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "read instance extension migration journal {}: {error}",
                path.display()
            ));
        }
    };
    let journal: InstanceExtensionMigrationJournal =
        serde_json::from_str(&content).map_err(|error| {
            anyhow::anyhow!(
                "parse instance extension migration journal {}: {error}",
                path.display()
            )
        })?;
    validate_instance_extension_migration_journal(&journal)
        .map_err(|error| anyhow::anyhow!("invalid journal {}: {error:#}", path.display()))?;
    Ok(Some(journal))
}

fn write_instance_extension_migration_journal(
    path: &Path,
    journal: &InstanceExtensionMigrationJournal,
) -> Result<(), anyhow::Error> {
    let json = serde_json::to_vec(journal)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(path, |file| file.write_all(&json))
        .map_err(|error| {
            anyhow::anyhow!(
                "durably replace instance extension migration journal {}: {error}",
                path.display()
            )
        })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ParsedUid<'a> {
    Repo {
        instance: &'a str,
        repo_hash: &'a str,
    },
    File {
        instance: &'a str,
        repo_hash: &'a str,
        path_hash: &'a str,
    },
    Service {
        instance: &'a str,
        repo_hash: &'a str,
        name_hash: &'a str,
    },
    Symbol {
        instance: &'a str,
        repo_hash: &'a str,
        file_hash: &'a str,
        name_hash: &'a str,
        location: &'a str,
    },
    Project {
        instance: &'a str,
        name_hash: &'a str,
    },
    Vault {
        instance: &'a str,
        root_hash: &'a str,
    },
    LegacyRepo {
        instance: &'a str,
    },
    LegacyFile {
        instance: &'a str,
    },
    LegacySymbol {
        instance: &'a str,
    },
    LegacyProject {
        instance: &'a str,
    },
    LegacyVault {
        instance: &'a str,
    },
}

impl ParsedUid<'_> {
    fn instance(&self) -> &str {
        match self {
            Self::Repo { instance, .. }
            | Self::File { instance, .. }
            | Self::Service { instance, .. }
            | Self::Symbol { instance, .. }
            | Self::Project { instance, .. }
            | Self::Vault { instance, .. }
            | Self::LegacyRepo { instance }
            | Self::LegacyFile { instance }
            | Self::LegacySymbol { instance }
            | Self::LegacyProject { instance }
            | Self::LegacyVault { instance } => instance,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Repo { .. } => "Repo",
            Self::File { .. } => "File",
            Self::Service { .. } => "Service",
            Self::Symbol { .. } => "Symbol",
            Self::Project { .. } => "Project",
            Self::Vault { .. } => "Vault",
            Self::LegacyRepo { .. } => "Repo",
            Self::LegacyFile { .. } => "File",
            Self::LegacySymbol { .. } => "Symbol",
            Self::LegacyProject { .. } => "Project",
            Self::LegacyVault { .. } => "Vault",
        }
    }

    fn is_legacy(&self) -> bool {
        matches!(
            self,
            Self::LegacyRepo { .. }
                | Self::LegacyFile { .. }
                | Self::LegacySymbol { .. }
                | Self::LegacyProject { .. }
                | Self::LegacyVault { .. }
        )
    }

    fn is_project(&self) -> bool {
        matches!(self, Self::Project { .. } | Self::LegacyProject { .. })
    }

    fn is_legacy_code(&self) -> bool {
        matches!(
            self,
            Self::LegacyRepo { .. } | Self::LegacyFile { .. } | Self::LegacySymbol { .. }
        )
    }

    fn is_legacy_vault(&self) -> bool {
        matches!(self, Self::LegacyVault { .. })
    }
}

fn is_uid_hash(value: &str) -> bool {
    value.len() == 12
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn parse_instance_migration_uid(uid: &str) -> Result<ParsedUid<'_>, anyhow::Error> {
    let parts: Vec<&str> = uid.split(':').collect();
    let invalid = || anyhow::anyhow!("non-canonical instance extension UID {uid:?}");
    let valid_legacy_parts = |parts: &[&str]| {
        uid.len() <= 4096
            && parts
                .iter()
                .all(|part| !part.is_empty() && !part.chars().any(char::is_control))
    };
    match parts.as_slice() {
        ["repo", instance, repo_hash] if !instance.is_empty() && is_uid_hash(repo_hash) => {
            Ok(ParsedUid::Repo {
                instance,
                repo_hash,
            })
        }
        ["file", "repo", instance, repo_hash, path_hash]
            if !instance.is_empty() && is_uid_hash(repo_hash) && is_uid_hash(path_hash) =>
        {
            Ok(ParsedUid::File {
                instance,
                repo_hash,
                path_hash,
            })
        }
        ["svc", "repo", instance, repo_hash, name_hash]
            if !instance.is_empty() && is_uid_hash(repo_hash) && is_uid_hash(name_hash) =>
        {
            Ok(ParsedUid::Service {
                instance,
                repo_hash,
                name_hash,
            })
        }
        [
            "sym",
            "repo",
            instance,
            repo_hash,
            file_hash,
            name_hash,
            line,
        ] if !instance.is_empty()
            && is_uid_hash(repo_hash)
            && is_uid_hash(file_hash)
            && is_uid_hash(name_hash) =>
        {
            if !matches!(
                nestweaver_schema::uid::parse_canonical_entity_uid(uid),
                Some(nestweaver_schema::uid::CanonicalEntityUid::Symbol { .. })
            ) {
                return Err(invalid());
            }
            Ok(ParsedUid::Symbol {
                instance,
                repo_hash,
                file_hash,
                name_hash,
                location: line,
            })
        }
        ["proj", instance, name_hash] if !instance.is_empty() && is_uid_hash(name_hash) => {
            Ok(ParsedUid::Project {
                instance,
                name_hash,
            })
        }
        ["vlt", instance, root_hash] if !instance.is_empty() && is_uid_hash(root_hash) => {
            Ok(ParsedUid::Vault {
                instance,
                root_hash,
            })
        }
        ["repo", instance, rest @ ..]
            if !instance.is_empty() && !rest.is_empty() && valid_legacy_parts(rest) =>
        {
            Ok(ParsedUid::LegacyRepo { instance })
        }
        ["file", "repo", instance, rest @ ..]
            if !instance.is_empty() && !rest.is_empty() && valid_legacy_parts(rest) =>
        {
            Ok(ParsedUid::LegacyFile { instance })
        }
        ["sym", "repo", instance, rest @ ..]
            if !instance.is_empty() && !rest.is_empty() && valid_legacy_parts(rest) =>
        {
            Ok(ParsedUid::LegacySymbol { instance })
        }
        ["proj", instance, rest @ ..]
            if !instance.is_empty() && !rest.is_empty() && valid_legacy_parts(rest) =>
        {
            Ok(ParsedUid::LegacyProject { instance })
        }
        ["vlt", instance, rest @ ..]
            if !instance.is_empty() && !rest.is_empty() && valid_legacy_parts(rest) =>
        {
            Ok(ParsedUid::LegacyVault { instance })
        }
        _ => Err(invalid()),
    }
}

fn validate_deterministic_destination(
    source: ParsedUid<'_>,
    destination: ParsedUid<'_>,
) -> Result<(), anyhow::Error> {
    let matches = match (source, destination) {
        (
            ParsedUid::Repo {
                repo_hash: source, ..
            },
            ParsedUid::Repo {
                repo_hash: destination,
                ..
            },
        ) => source == destination,
        (
            ParsedUid::File {
                repo_hash: source_repo,
                path_hash: source_path,
                ..
            },
            ParsedUid::File {
                repo_hash: destination_repo,
                path_hash: destination_path,
                ..
            },
        ) => source_repo == destination_repo && source_path == destination_path,
        (
            ParsedUid::Service {
                repo_hash: source_repo,
                name_hash: source_name,
                ..
            },
            ParsedUid::Service {
                repo_hash: destination_repo,
                name_hash: destination_name,
                ..
            },
        ) => source_repo == destination_repo && source_name == destination_name,
        (
            ParsedUid::Symbol {
                repo_hash: source_repo,
                file_hash: source_file,
                name_hash: source_name,
                location: source_location,
                ..
            },
            ParsedUid::Symbol {
                repo_hash: destination_repo,
                file_hash: destination_file,
                name_hash: destination_name,
                location: destination_location,
                ..
            },
        ) => {
            source_repo == destination_repo
                && source_file == destination_file
                && source_name == destination_name
                && source_location == destination_location
        }
        (ParsedUid::Project { .. }, ParsedUid::Project { .. }) => true,
        (
            ParsedUid::Vault {
                root_hash: source, ..
            },
            ParsedUid::Vault {
                root_hash: destination,
                ..
            },
        ) => source == destination,
        (ParsedUid::LegacyRepo { .. }, ParsedUid::Repo { .. })
        | (ParsedUid::LegacyFile { .. }, ParsedUid::File { .. })
        | (ParsedUid::LegacySymbol { .. }, ParsedUid::Symbol { .. })
        | (ParsedUid::LegacyProject { .. }, ParsedUid::Project { .. })
        | (ParsedUid::LegacyVault { .. }, ParsedUid::Vault { .. })
        | (ParsedUid::Project { .. }, ParsedUid::LegacyProject { .. })
        | (ParsedUid::LegacyProject { .. }, ParsedUid::LegacyProject { .. }) => true,
        _ => false,
    };
    if !matches {
        anyhow::bail!("instance extension UID remap has a non-deterministic destination");
    }
    Ok(())
}

fn validate_journal_mappings(
    from_id: &str,
    to_id: &str,
    mappings: &[JournalUidRemap],
) -> Result<(), anyhow::Error> {
    if from_id.is_empty() || to_id.is_empty() || from_id == to_id {
        anyhow::bail!("instance extension migration IDs must be non-empty and distinct");
    }
    let mut previous_source: Option<&str> = None;
    let sources: BTreeSet<&str> = mappings
        .iter()
        .map(|mapping| mapping.source_uid.as_str())
        .collect();
    for mapping in mappings {
        if mapping.source_uid == mapping.destination_uid {
            anyhow::bail!(
                "instance extension UID remap source equals destination: {}",
                mapping.source_uid
            );
        }
        if sources.contains(mapping.destination_uid.as_str()) {
            anyhow::bail!(
                "instance extension UID remap chains are unsupported: {} is also a source",
                mapping.destination_uid
            );
        }
        if previous_source.is_some_and(|previous| previous >= mapping.source_uid.as_str()) {
            anyhow::bail!("instance extension UID remaps must be strictly source-UID sorted");
        }
        previous_source = Some(&mapping.source_uid);

        let source = parse_instance_migration_uid(&mapping.source_uid)?;
        let destination = parse_instance_migration_uid(&mapping.destination_uid)?;
        if destination.is_legacy() && !destination.is_project() {
            anyhow::bail!(
                "instance extension UID remap destination is non-canonical: {}",
                mapping.destination_uid
            );
        }
        if source.kind() != destination.kind() {
            anyhow::bail!(
                "instance extension UID remap changes kind from {} to {}",
                source.kind(),
                destination.kind()
            );
        }
        if destination.instance() != to_id {
            anyhow::bail!(
                "instance extension UID remap destination belongs to {:?}, expected {:?}",
                destination.instance(),
                to_id
            );
        }
        let target_project_loser = source.is_project() && source.instance() == to_id;
        if source.instance() != from_id
            && !target_project_loser
            && !source.is_legacy_code()
            && !source.is_legacy_vault()
        {
            anyhow::bail!(
                "instance extension UID remap source belongs to {:?}, expected {:?}",
                source.instance(),
                from_id
            );
        }
        // A target-instance source is explicitly a legacy duplicate Project
        // loser selected by the deterministic graph collision plan.
        validate_deterministic_destination(source, destination)?;
    }
    Ok(())
}

fn validate_finalizer_plan(
    from_id: &str,
    mappings: &[JournalUidRemap],
    finalizers: &InstanceMigrationFinalizerPlan,
) -> Result<(), anyhow::Error> {
    let mut previous_repo_uid: Option<&str> = None;
    for repo_uid in &finalizers.repo_uids {
        let valid_source_scope = match parse_instance_migration_uid(repo_uid) {
            Ok(ParsedUid::Repo { instance, .. }) => instance == from_id,
            Ok(ParsedUid::LegacyRepo { .. }) => true,
            _ => false,
        };
        if !valid_source_scope {
            anyhow::bail!("invalid source repo finalizer scope {repo_uid:?}");
        }
        if previous_repo_uid.is_some_and(|previous| previous >= repo_uid.as_str()) {
            anyhow::bail!("repo finalizer scopes must be strictly UID sorted");
        }
        previous_repo_uid = Some(repo_uid);
    }

    let finalizer_repo_uids: BTreeSet<&str> =
        finalizers.repo_uids.iter().map(String::as_str).collect();
    for mapping in mappings {
        let source = parse_instance_migration_uid(&mapping.source_uid)?;
        if matches!(
            source,
            ParsedUid::Repo { .. } | ParsedUid::LegacyRepo { .. }
        ) && !finalizer_repo_uids.contains(mapping.source_uid.as_str())
        {
            anyhow::bail!(
                "repo UID remap source is missing from finalizer scopes: {}",
                mapping.source_uid
            );
        }
    }
    Ok(())
}

fn canonical_finalizer_plan(
    from_id: &str,
    mappings: &[JournalUidRemap],
    finalizers: &InstanceMigrationFinalizerPlan,
) -> Result<InstanceMigrationFinalizerPlan, anyhow::Error> {
    let mut canonical = finalizers.clone();
    canonical.repo_uids.sort();
    canonical.repo_uids.dedup();
    validate_finalizer_plan(from_id, mappings, &canonical)?;
    Ok(canonical)
}

// Keep the fingerprint inputs explicit: this tuple is the journal's tamper
// detection schema, so each persisted field must remain visible at the call
// site instead of being hidden in an unstructured parameter bundle.
#[allow(clippy::too_many_arguments)]
fn plan_fingerprint(
    from_id: &str,
    to_id: &str,
    mappings: &[JournalUidRemap],
    handoffs: &[JournalHandoff],
    repo_recoveries: &[JournalRepoRecovery],
    vault_recoveries: &[JournalVaultRecovery],
    project_recoveries: &[JournalProjectRecovery],
    finalizers: &InstanceMigrationFinalizerPlan,
    extension_metadata_required: bool,
) -> Result<String, anyhow::Error> {
    let payload = serde_json::to_vec(&(
        INSTANCE_MIGRATION_VERSION,
        from_id,
        to_id,
        mappings,
        handoffs,
        repo_recoveries,
        vault_recoveries,
        project_recoveries,
        finalizers,
        extension_metadata_required,
    ))?;
    let digest = Sha256::digest(payload);
    let mut fingerprint = String::with_capacity(digest.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        fingerprint.push(HEX[(byte >> 4) as usize] as char);
        fingerprint.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(fingerprint)
}

fn operation_id(from_id: &str, to_id: &str, fingerprint: &str) -> String {
    format!("instance-merge:{from_id}:{to_id}:{fingerprint}")
}

fn validate_instance_extension_migration_journal(
    journal: &InstanceExtensionMigrationJournal,
) -> Result<(), anyhow::Error> {
    if journal.version != INSTANCE_MIGRATION_VERSION {
        anyhow::bail!(
            "unsupported instance extension migration journal version {}",
            journal.version
        );
    }
    validate_journal_mappings(&journal.from_id, &journal.to_id, &journal.mappings)?;
    let mapping_pairs: BTreeSet<_> = journal
        .mappings
        .iter()
        .map(|mapping| {
            (
                mapping.source_uid.as_str(),
                mapping.destination_uid.as_str(),
            )
        })
        .collect();
    let mut previous_handoff: Option<&JournalHandoff> = None;
    for handoff in &journal.handoffs {
        if previous_handoff.is_some_and(|previous| previous >= handoff) {
            anyhow::bail!("instance extension handoffs must be strictly sorted");
        }
        previous_handoff = Some(handoff);
        if !mapping_pairs.contains(&(
            handoff.source_uid.as_str(),
            handoff.predicted_destination_uid.as_str(),
        )) {
            anyhow::bail!("instance extension handoff is not bound to an exact UID remap");
        }
        let kind = parse_instance_migration_uid(&handoff.source_uid)?.kind();
        let identity_kind = match handoff.identity {
            JournalHandoffIdentity::File { .. } => "File",
            JournalHandoffIdentity::Service { .. } => "Service",
            JournalHandoffIdentity::Symbol { .. } => "Symbol",
        };
        if kind != identity_kind {
            anyhow::bail!("instance extension handoff kind does not match its source UID");
        }
    }
    let mut previous_recovery: Option<&JournalRepoRecovery> = None;
    for recovery in &journal.repo_recoveries {
        if previous_recovery.is_some_and(|previous| previous >= recovery) {
            anyhow::bail!("instance Repo recoveries must be strictly sorted");
        }
        previous_recovery = Some(recovery);
        if !mapping_pairs.contains(&(
            recovery.source_uid.as_str(),
            recovery.destination_uid.as_str(),
        )) {
            anyhow::bail!("instance Repo recovery is not bound to an exact UID remap");
        }
        if parse_instance_migration_uid(&recovery.source_uid)?.kind() != "Repo"
            || parse_instance_migration_uid(&recovery.destination_uid)?.kind() != "Repo"
            || nestweaver_schema::repo_uid(&journal.to_id, &recovery.url)
                != recovery.destination_uid
        {
            anyhow::bail!("instance Repo recovery identity is not deterministic");
        }
    }
    let mut previous_vault_recovery: Option<&JournalVaultRecovery> = None;
    for recovery in &journal.vault_recoveries {
        if previous_vault_recovery.is_some_and(|previous| previous >= recovery) {
            anyhow::bail!("instance Vault recoveries must be strictly sorted");
        }
        previous_vault_recovery = Some(recovery);
        if !mapping_pairs.contains(&(
            recovery.source_uid.as_str(),
            recovery.destination_uid.as_str(),
        )) {
            anyhow::bail!("instance Vault recovery is not bound to an exact UID remap");
        }
        if parse_instance_migration_uid(&recovery.source_uid)?.kind() != "Vault"
            || parse_instance_migration_uid(&recovery.destination_uid)?.kind() != "Vault"
            || nestweaver_schema::vault_uid(&journal.to_id, &recovery.root_path)
                != recovery.destination_uid
        {
            anyhow::bail!("instance Vault recovery identity is not deterministic");
        }
    }
    let mut previous_project_recovery: Option<&JournalProjectRecovery> = None;
    for recovery in &journal.project_recoveries {
        if previous_project_recovery.is_some_and(|previous| previous >= recovery) {
            anyhow::bail!("instance Project recoveries must be strictly sorted");
        }
        previous_project_recovery = Some(recovery);
        if !mapping_pairs.contains(&(
            recovery.source_uid.as_str(),
            recovery.destination_uid.as_str(),
        )) {
            anyhow::bail!("instance Project recovery is not bound to an exact UID remap");
        }
        if parse_instance_migration_uid(&recovery.source_uid)?.kind() != "Project"
            || parse_instance_migration_uid(&recovery.destination_uid)?.kind() != "Project"
            || nestweaver_schema::project_uid(&journal.to_id, &recovery.name)
                != recovery.destination_uid
        {
            anyhow::bail!("instance Project recovery identity is not deterministic");
        }
    }
    validate_finalizer_plan(&journal.from_id, &journal.mappings, &journal.finalizers)?;
    if journal.mappings.is_empty()
        && journal.finalizers.repo_uids.is_empty()
        && !journal.finalizers.search_reconciliation_required
    {
        anyhow::bail!("instance migration journal has no graph or finalizer work");
    }
    if journal.extension_metadata_required && journal.mappings.is_empty() {
        anyhow::bail!("extension metadata migration requires at least one UID remap");
    }
    let fingerprint = plan_fingerprint(
        &journal.from_id,
        &journal.to_id,
        &journal.mappings,
        &journal.handoffs,
        &journal.repo_recoveries,
        &journal.vault_recoveries,
        &journal.project_recoveries,
        &journal.finalizers,
        journal.extension_metadata_required,
    )?;
    if journal.plan_fingerprint != fingerprint {
        anyhow::bail!("instance extension migration plan fingerprint mismatch");
    }
    if journal.operation_id != operation_id(&journal.from_id, &journal.to_id, &fingerprint) {
        anyhow::bail!("instance extension migration operation identity mismatch");
    }
    Ok(())
}

fn canonical_journal_mappings(
    from_id: &str,
    to_id: &str,
    mappings: &[nestweaver_store::InstanceUidRemap],
) -> Result<Vec<JournalUidRemap>, anyhow::Error> {
    let mut mappings: Vec<_> = mappings
        .iter()
        .map(|mapping| JournalUidRemap {
            source_uid: mapping.source_uid.clone(),
            destination_uid: mapping.destination_uid.clone(),
        })
        .collect();
    mappings.sort();
    validate_journal_mappings(from_id, to_id, &mappings)?;
    Ok(mappings)
}

fn canonical_journal_handoffs(
    handoffs: &[nestweaver_store::InstanceUidHandoff],
) -> Vec<JournalHandoff> {
    let mut handoffs: Vec<_> = handoffs
        .iter()
        .map(|handoff| JournalHandoff {
            source_uid: handoff.source_uid.clone(),
            predicted_destination_uid: handoff.predicted_destination_uid.clone(),
            identity: match &handoff.identity {
                nestweaver_store::InstanceUidHandoffIdentity::File {
                    destination_repo_uid,
                    path,
                } => JournalHandoffIdentity::File {
                    destination_repo_uid: destination_repo_uid.clone(),
                    path: path.clone(),
                },
                nestweaver_store::InstanceUidHandoffIdentity::Service {
                    destination_repo_uid,
                    name,
                } => JournalHandoffIdentity::Service {
                    destination_repo_uid: destination_repo_uid.clone(),
                    name: name.clone(),
                },
                nestweaver_store::InstanceUidHandoffIdentity::Symbol {
                    destination_repo_uid,
                    canonical_id,
                    file_path,
                    name,
                    kind,
                } => JournalHandoffIdentity::Symbol {
                    destination_repo_uid: destination_repo_uid.clone(),
                    canonical_id: canonical_id.clone(),
                    file_path: file_path.clone(),
                    name: name.clone(),
                    kind_name: kind.clone(),
                },
            },
        })
        .collect();
    handoffs.sort();
    handoffs.dedup();
    handoffs
}

fn canonical_repo_recoveries(
    recoveries: &[nestweaver_store::InstanceRepoRecovery],
) -> Vec<JournalRepoRecovery> {
    let mut recoveries: Vec<_> = recoveries
        .iter()
        .map(|recovery| JournalRepoRecovery {
            source_uid: recovery.source_uid.clone(),
            destination_uid: recovery.destination_uid.clone(),
            url: recovery.url.clone(),
            staleness_commits_behind: recovery.staleness_commits_behind,
            name: recovery.name.clone(),
            root_path: recovery.root_path.clone(),
        })
        .collect();
    recoveries.sort();
    recoveries.dedup();
    recoveries
}

fn canonical_vault_recoveries(
    recoveries: &[nestweaver_store::InstanceVaultRecovery],
) -> Vec<JournalVaultRecovery> {
    let mut recoveries: Vec<_> = recoveries
        .iter()
        .map(|recovery| JournalVaultRecovery {
            source_uid: recovery.source_uid.clone(),
            destination_uid: recovery.destination_uid.clone(),
            name: recovery.name.clone(),
            root_path: recovery.root_path.clone(),
        })
        .collect();
    recoveries.sort();
    recoveries.dedup();
    recoveries
}

fn canonical_project_recoveries(
    recoveries: &[nestweaver_store::InstanceProjectRecovery],
) -> Vec<JournalProjectRecovery> {
    let mut recoveries: Vec<_> = recoveries
        .iter()
        .map(|recovery| JournalProjectRecovery {
            source_uid: recovery.source_uid.clone(),
            destination_uid: recovery.destination_uid.clone(),
            name: recovery.name.clone(),
            summary: recovery.summary.clone(),
        })
        .collect();
    recoveries.sort();
    recoveries.dedup();
    recoveries
}

fn merge_extension_properties(
    store: &mut ExtensionStore,
    to_id: &str,
    mappings: &[JournalUidRemap],
) -> bool {
    let source_properties: BTreeMap<String, HashMap<String, serde_json::Value>> = mappings
        .iter()
        .filter_map(|mapping| {
            store
                .get(&mapping.source_uid)
                .cloned()
                .map(|properties| (mapping.source_uid.clone(), properties))
        })
        .collect();
    let mut changed = false;
    let mut ordered_mappings: Vec<&JournalUidRemap> = mappings.iter().collect();
    ordered_mappings.sort_by(|left, right| {
        let left_is_target_project = parse_instance_migration_uid(&left.source_uid)
            .is_ok_and(|uid| uid.is_project() && uid.instance() == to_id);
        let right_is_target_project = parse_instance_migration_uid(&right.source_uid)
            .is_ok_and(|uid| uid.is_project() && uid.instance() == to_id);
        (!left_is_target_project)
            .cmp(&(!right_is_target_project))
            .then_with(|| left.source_uid.cmp(&right.source_uid))
    });
    for mapping in ordered_mappings {
        let Some(properties) = source_properties.get(&mapping.source_uid) else {
            continue;
        };
        let destination = store.entry(mapping.destination_uid.clone()).or_default();
        let mut property_names: Vec<&String> = properties.keys().collect();
        property_names.sort();
        for name in property_names {
            if !destination.contains_key(name) {
                destination.insert(name.clone(), properties[name].clone());
                changed = true;
            }
        }
    }
    changed
}

// Journal construction mirrors the persisted migration fields one-for-one;
// retaining that shape makes it harder to omit a field from the fingerprint.
#[allow(clippy::too_many_arguments)]
fn journal_for_plan(
    from_id: &str,
    to_id: &str,
    mappings: Vec<JournalUidRemap>,
    handoffs: Vec<JournalHandoff>,
    repo_recoveries: Vec<JournalRepoRecovery>,
    vault_recoveries: Vec<JournalVaultRecovery>,
    project_recoveries: Vec<JournalProjectRecovery>,
    finalizers: InstanceMigrationFinalizerPlan,
    extension_metadata_required: bool,
    phase: InstanceMigrationPhase,
) -> Result<InstanceExtensionMigrationJournal, anyhow::Error> {
    let plan_fingerprint = plan_fingerprint(
        from_id,
        to_id,
        &mappings,
        &handoffs,
        &repo_recoveries,
        &vault_recoveries,
        &project_recoveries,
        &finalizers,
        extension_metadata_required,
    )?;
    Ok(InstanceExtensionMigrationJournal {
        version: INSTANCE_MIGRATION_VERSION,
        phase,
        operation_id: operation_id(from_id, to_id, &plan_fingerprint),
        plan_fingerprint,
        from_id: from_id.to_string(),
        to_id: to_id.to_string(),
        mappings,
        handoffs,
        repo_recoveries,
        vault_recoveries,
        project_recoveries,
        finalizers,
        extension_metadata_required,
    })
}

/// Load and strictly validate an unfinished instance extension migration.
/// A missing journal is represented by an inactive migration.
pub fn pending_instance_extension_migration(
    db_path: &Path,
) -> Result<InstanceExtensionMigration, anyhow::Error> {
    let journal_path = instance_extension_migration_journal_path(db_path);
    let journal = load_instance_extension_migration_journal(&journal_path)?;
    if journal
        .as_ref()
        .is_some_and(|journal| journal.extension_metadata_required)
        && load_extensions_strict(&sidecar_path(db_path))?.is_none()
    {
        anyhow::bail!(
            "instance extension migration journal {} exists but extension sidecar is missing",
            journal_path.display()
        );
    }
    Ok(InstanceExtensionMigration { journal })
}

/// Durably record the exact extension migration plan before graph mutation.
///
/// Preparation does not publish destination keys, so queries cannot observe
/// duplicate old/new metadata before the graph commits. If a journal already
/// exists, the current graph plan must match it exactly; same-pair journals are
/// never unioned with newly supplied mappings.
pub fn prepare_instance_extension_migration(
    db_path: &Path,
    from_id: &str,
    to_id: &str,
    mappings: &[nestweaver_store::InstanceUidRemap],
) -> Result<InstanceExtensionMigration, anyhow::Error> {
    let mut repo_uids: Vec<String> = mappings
        .iter()
        .filter(|mapping| mapping.source_uid.starts_with("repo:"))
        .map(|mapping| mapping.source_uid.clone())
        .collect();
    repo_uids.sort();
    repo_uids.dedup();
    prepare_instance_extension_migration_with_finalizers(
        db_path,
        from_id,
        to_id,
        mappings,
        &InstanceMigrationFinalizerPlan {
            repo_uids,
            search_reconciliation_required: false,
        },
    )
}

/// Durably prepare an instance migration together with its exact post-graph
/// reconciliation context.
pub fn prepare_instance_extension_migration_with_finalizers(
    db_path: &Path,
    from_id: &str,
    to_id: &str,
    mappings: &[nestweaver_store::InstanceUidRemap],
    finalizers: &InstanceMigrationFinalizerPlan,
) -> Result<InstanceExtensionMigration, anyhow::Error> {
    prepare_instance_extension_migration_with_finalizers_and_write(
        db_path,
        from_id,
        to_id,
        mappings,
        &[],
        &[],
        &[],
        &[],
        finalizers,
        write_instance_extension_migration_journal,
    )
}

/// Prepare an instance migration with the stable identities needed to hand
/// authored File, Service, and Symbol metadata to the first post-merge index
/// publication instead of trusting a predicted line-derived UID.
pub fn prepare_instance_uid_migration_with_finalizers(
    db_path: &Path,
    from_id: &str,
    to_id: &str,
    plan: &nestweaver_store::InstanceUidMigrationPlan,
    finalizers: &InstanceMigrationFinalizerPlan,
) -> Result<InstanceExtensionMigration, anyhow::Error> {
    prepare_instance_extension_migration_with_finalizers_and_write(
        db_path,
        from_id,
        to_id,
        &plan.remaps,
        &plan.handoffs,
        &plan.repo_recoveries,
        &plan.vault_recoveries,
        &plan.project_recoveries,
        finalizers,
        write_instance_extension_migration_journal,
    )
}

#[cfg(test)]
fn prepare_instance_extension_migration_with_write<F>(
    db_path: &Path,
    from_id: &str,
    to_id: &str,
    mappings: &[nestweaver_store::InstanceUidRemap],
    write_journal: F,
) -> Result<InstanceExtensionMigration, anyhow::Error>
where
    F: FnOnce(&Path, &InstanceExtensionMigrationJournal) -> Result<(), anyhow::Error>,
{
    let mut repo_uids: Vec<String> = mappings
        .iter()
        .filter(|mapping| mapping.source_uid.starts_with("repo:"))
        .map(|mapping| mapping.source_uid.clone())
        .collect();
    repo_uids.sort();
    repo_uids.dedup();
    prepare_instance_extension_migration_with_finalizers_and_write(
        db_path,
        from_id,
        to_id,
        mappings,
        &[],
        &[],
        &[],
        &[],
        &InstanceMigrationFinalizerPlan {
            repo_uids,
            search_reconciliation_required: false,
        },
        write_journal,
    )
}

// This private plumbing function keeps each graph-derived input and the
// injectable durable writer explicit so recovery tests can bind and replay an
// exact plan without an intermediate, lossy parameter object.
#[allow(clippy::too_many_arguments)]
fn prepare_instance_extension_migration_with_finalizers_and_write<F>(
    db_path: &Path,
    from_id: &str,
    to_id: &str,
    mappings: &[nestweaver_store::InstanceUidRemap],
    handoffs: &[nestweaver_store::InstanceUidHandoff],
    repo_recoveries: &[nestweaver_store::InstanceRepoRecovery],
    vault_recoveries: &[nestweaver_store::InstanceVaultRecovery],
    project_recoveries: &[nestweaver_store::InstanceProjectRecovery],
    finalizers: &InstanceMigrationFinalizerPlan,
    write_journal: F,
) -> Result<InstanceExtensionMigration, anyhow::Error>
where
    F: FnOnce(&Path, &InstanceExtensionMigrationJournal) -> Result<(), anyhow::Error>,
{
    let extension_path = sidecar_path(db_path);
    let journal_path = instance_extension_migration_journal_path(db_path);
    let store = load_extensions_strict(&extension_path)?;
    let existing_journal = load_instance_extension_migration_journal(&journal_path)?;
    let current_mappings =
        canonical_journal_mappings(from_id, to_id, mappings).map_err(|error| {
            anyhow::anyhow!("exact current graph plan does not match journal: {error}")
        })?;
    let current_handoffs = canonical_journal_handoffs(handoffs);
    let current_repo_recoveries = canonical_repo_recoveries(repo_recoveries);
    let current_vault_recoveries = canonical_vault_recoveries(vault_recoveries);
    let current_project_recoveries = canonical_project_recoveries(project_recoveries);
    let current_finalizers = canonical_finalizer_plan(from_id, &current_mappings, finalizers)
        .map_err(|error| {
            anyhow::anyhow!("exact current finalizer plan does not match journal: {error}")
        })?;
    let extension_metadata_required = store.as_ref().is_some_and(|store| {
        current_mappings
            .iter()
            .any(|mapping| store.contains_key(&mapping.source_uid))
    });

    if let Some(journal) = existing_journal {
        if journal.from_id != from_id || journal.to_id != to_id {
            anyhow::bail!(
                "unfinished instance extension migration {} -> {} conflicts with requested {} -> {}",
                journal.from_id,
                journal.to_id,
                from_id,
                to_id
            );
        }
        if journal.phase != InstanceMigrationPhase::Prepared
            || journal.mappings != current_mappings
            || journal.handoffs != current_handoffs
            || journal.repo_recoveries != current_repo_recoveries
            || journal.vault_recoveries != current_vault_recoveries
            || journal.project_recoveries != current_project_recoveries
            || journal.finalizers != current_finalizers
            || journal.extension_metadata_required != extension_metadata_required
            || journal.plan_fingerprint
                != plan_fingerprint(
                    from_id,
                    to_id,
                    &current_mappings,
                    &current_handoffs,
                    &current_repo_recoveries,
                    &current_vault_recoveries,
                    &current_project_recoveries,
                    &current_finalizers,
                    extension_metadata_required,
                )?
        {
            anyhow::bail!(
                "unfinished instance extension migration does not match the exact current graph and finalizer plan"
            );
        }
        nestweaver_store::durable_sidecar::sync_parent_directory_durable(&journal_path).map_err(
            |error| {
                anyhow::anyhow!(
                    "confirm prepared journal {}: {error}",
                    journal_path.display()
                )
            },
        )?;
        return Ok(InstanceExtensionMigration {
            journal: Some(journal),
        });
    }

    if current_mappings.is_empty()
        && current_finalizers.repo_uids.is_empty()
        && !current_finalizers.search_reconciliation_required
    {
        return Ok(InstanceExtensionMigration { journal: None });
    }
    let journal = journal_for_plan(
        from_id,
        to_id,
        current_mappings,
        current_handoffs,
        current_repo_recoveries,
        current_vault_recoveries,
        current_project_recoveries,
        current_finalizers,
        extension_metadata_required,
        InstanceMigrationPhase::Prepared,
    )?;
    write_journal(&journal_path, &journal)?;
    Ok(InstanceExtensionMigration {
        journal: Some(journal),
    })
}

/// Durably record that the graph mutation for a prepared plan succeeded.
pub fn mark_instance_extension_migration_graph_applied(
    db_path: &Path,
    migration: &InstanceExtensionMigration,
) -> Result<InstanceExtensionMigration, anyhow::Error> {
    let Some(expected) = &migration.journal else {
        return Ok(migration.clone());
    };
    let journal_path = instance_extension_migration_journal_path(db_path);
    let mut current =
        load_instance_extension_migration_journal(&journal_path)?.ok_or_else(|| {
            anyhow::anyhow!(
                "instance extension migration journal {} disappeared before graph commit",
                journal_path.display()
            )
        })?;
    if &current != expected {
        anyhow::bail!("instance extension migration journal changed before graph commit");
    }
    if current.phase != InstanceMigrationPhase::Prepared {
        anyhow::bail!("instance extension migration journal was not in prepared phase");
    }
    current.phase = InstanceMigrationPhase::GraphApplied;
    write_instance_extension_migration_journal(&journal_path, &current)?;
    Ok(InstanceExtensionMigration {
        journal: Some(current),
    })
}

/// Durably record that every required generation/PageRank, code-sidecar, and
/// search-index finalizer completed. Extension metadata is not published and
/// the recovery journal is not removed until this phase is durable.
pub fn mark_instance_extension_migration_reconciled(
    db_path: &Path,
    migration: &InstanceExtensionMigration,
) -> Result<InstanceExtensionMigration, anyhow::Error> {
    let Some(expected) = &migration.journal else {
        return Ok(migration.clone());
    };
    let journal_path = instance_extension_migration_journal_path(db_path);
    let mut current =
        load_instance_extension_migration_journal(&journal_path)?.ok_or_else(|| {
            anyhow::anyhow!(
                "instance extension migration journal {} disappeared before reconciliation",
                journal_path.display()
            )
        })?;
    if &current != expected {
        anyhow::bail!("instance extension migration journal changed before reconciliation");
    }
    if current.phase != InstanceMigrationPhase::GraphApplied {
        anyhow::bail!("instance extension migration journal was not graph-applied");
    }
    current.phase = InstanceMigrationPhase::Reconciled;
    write_instance_extension_migration_journal(&journal_path, &current)?;
    Ok(InstanceExtensionMigration {
        journal: Some(current),
    })
}

/// Atomically publish migrated extension properties after graph success.
///
/// Existing winner properties win exact key conflicts. Legacy target Project
/// losers fill missing keys in lexical UID order, then source-instance nodes
/// fill remaining keys in lexical UID order. The journal is durably removed
/// only after the source-free sidecar replacement is durable.
pub fn finalize_instance_extension_migration(
    db_path: &Path,
    migration: &InstanceExtensionMigration,
) -> Result<(), anyhow::Error> {
    finalize_instance_extension_migration_with_remove(db_path, migration, |path| {
        nestweaver_store::durable_sidecar::remove_file_durable_if_exists(path)
    })
}

fn next_extension_handoff_generation(db_path: &Path) -> Result<u64, anyhow::Error> {
    let generation_path = crate::sidecar_path(db_path, ".generation");
    let generation = std::fs::read_to_string(&generation_path)
        .map_err(|error| {
            anyhow::anyhow!(
                "read graph generation {}: {error}",
                generation_path.display()
            )
        })?
        .trim()
        .parse::<u64>()
        .map_err(|error| {
            anyhow::anyhow!(
                "parse graph generation {}: {error}",
                generation_path.display()
            )
        })?;
    generation
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("graph generation exhausted before extension handoff"))
}

fn finalize_instance_extension_migration_with_remove<F>(
    db_path: &Path,
    migration: &InstanceExtensionMigration,
    remove_journal: F,
) -> Result<(), anyhow::Error>
where
    F: FnOnce(&Path) -> Result<bool, std::io::Error>,
{
    let Some(journal) = &migration.journal else {
        return Ok(());
    };
    let extension_path = sidecar_path(db_path);
    let journal_path = instance_extension_migration_journal_path(db_path);
    let current = load_instance_extension_migration_journal(&journal_path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "instance extension migration journal {} disappeared before completion",
            journal_path.display()
        )
    })?;
    if &current != journal {
        anyhow::bail!("instance extension migration journal changed before completion");
    }
    if journal.phase != InstanceMigrationPhase::Reconciled {
        anyhow::bail!("instance migration finalizers are not durably marked reconciled");
    }
    if journal.extension_metadata_required {
        let mut store = load_extensions_strict(&extension_path)?.ok_or_else(|| {
            anyhow::anyhow!(
                "extension sidecar {} disappeared during instance migration",
                extension_path.display()
            )
        })?;
        let deferred_sources: BTreeSet<&str> = journal
            .handoffs
            .iter()
            .map(|handoff| handoff.source_uid.as_str())
            .collect();
        let pending_with_properties: Vec<_> = journal
            .handoffs
            .iter()
            .filter_map(|handoff| {
                store
                    .get(&handoff.source_uid)
                    .map(|properties| PendingExtensionHandoff {
                        operation_id: journal.operation_id.clone(),
                        activation_generation: 0,
                        source_uid: handoff.source_uid.clone(),
                        predicted_destination_uid: handoff.predicted_destination_uid.clone(),
                        identity: handoff.identity.clone(),
                        properties: properties
                            .iter()
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect(),
                    })
            })
            .collect();
        if !pending_with_properties.is_empty() {
            let activation_generation = next_extension_handoff_generation(db_path)?;
            let handoff_path = extension_handoff_journal_path(db_path);
            let mut entries = load_extension_handoff_journal(&handoff_path)?
                .map(|journal| journal.entries)
                .unwrap_or_default();
            for mut entry in pending_with_properties {
                entry.activation_generation = activation_generation;
                if let Some(existing) = entries.iter().find(|existing| {
                    existing.operation_id == entry.operation_id
                        && existing.source_uid == entry.source_uid
                }) {
                    if existing != &entry {
                        anyhow::bail!(
                            "existing extension handoff contradicts the reconciled migration"
                        );
                    }
                } else {
                    entries.push(entry);
                }
            }
            entries.sort_by(|left, right| {
                (&left.operation_id, &left.source_uid)
                    .cmp(&(&right.operation_id, &right.source_uid))
            });
            write_extension_handoff_journal(&handoff_path, entries)?;
        }

        let immediate_mappings: Vec<_> = journal
            .mappings
            .iter()
            .filter(|mapping| !deferred_sources.contains(mapping.source_uid.as_str()))
            .cloned()
            .collect();
        let mut changed =
            merge_extension_properties(&mut store, &journal.to_id, &immediate_mappings);
        for mapping in &journal.mappings {
            changed |= store.remove(&mapping.source_uid).is_some();
        }
        if changed {
            write_extension_store_durable(&extension_path, &store)?;
        } else {
            nestweaver_store::durable_sidecar::sync_parent_directory_durable(&extension_path)
                .map_err(|error| {
                    anyhow::anyhow!(
                        "confirm finalized extension sidecar {}: {error}",
                        extension_path.display()
                    )
                })?;
        }
    }
    if let Err(error) = remove_journal(&journal_path) {
        // A durable unlink can fail after the namespace removal but before its
        // parent directory sync. Restore the validated journal so startup can
        // retry instead of silently losing the recovery plan.
        if !journal_path.exists()
            && let Err(restore_error) =
                write_instance_extension_migration_journal(&journal_path, journal)
        {
            anyhow::bail!(
                "durably remove instance extension migration journal {}: {error}; restore retry journal failed: {restore_error:#}",
                journal_path.display()
            );
        }
        anyhow::bail!(
            "durably remove instance extension migration journal {}: {error}",
            journal_path.display()
        );
    }
    Ok(())
}

fn resolve_extension_handoff(
    store: &nestweaver_store::GraphStore,
    entry: &PendingExtensionHandoff,
) -> Result<Option<String>, anyhow::Error> {
    let mut matches = match &entry.identity {
        JournalHandoffIdentity::File {
            destination_repo_uid,
            path,
        } => store
            .list_files_by_repo(destination_repo_uid)?
            .into_iter()
            .filter(|(_, candidate_path)| candidate_path == path)
            .map(|(uid, _)| uid)
            .collect::<Vec<_>>(),
        JournalHandoffIdentity::Service {
            destination_repo_uid,
            name,
        } => store
            .list_services(None)?
            .into_iter()
            .filter(|service| service.repo_uid == *destination_repo_uid && service.name == *name)
            .map(|service| service.uid)
            .collect::<Vec<_>>(),
        JournalHandoffIdentity::Symbol {
            destination_repo_uid,
            canonical_id,
            file_path,
            name,
            kind_name,
        } => store
            .lookup_symbols_by_repo(destination_repo_uid)?
            .into_iter()
            .filter(|symbol| {
                if let Some(canonical_id) = canonical_id {
                    symbol.canonical_id.as_ref() == Some(canonical_id)
                } else {
                    symbol.file_path == *file_path
                        && symbol.name == *name
                        && symbol.kind.to_string() == *kind_name
                }
            })
            .map(|symbol| symbol.uid)
            .collect::<Vec<_>>(),
    };
    matches.sort();
    matches.dedup();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        count => anyhow::bail!(
            "extension handoff {} is ambiguous across {count} live nodes",
            entry.source_uid
        ),
    }
}

/// Publish pending authored metadata after a later index generation recreates
/// deferred nodes. Resolution is stable-identity based; zero matches remain
/// retryable and multiple matches fail closed without mutating either sidecar.
pub fn reconcile_extension_handoffs(
    store: &nestweaver_store::GraphStore,
    db_path: &Path,
) -> Result<usize, anyhow::Error> {
    let path = extension_handoff_journal_path(db_path);
    let Some(journal) = load_extension_handoff_journal(&path)? else {
        return Ok(0);
    };
    let generation = store.graph_generation();
    let mut resolved = Vec::new();
    for (index, entry) in journal.entries.iter().enumerate() {
        if generation < entry.activation_generation {
            continue;
        }
        if let Some(uid) = resolve_extension_handoff(store, entry)? {
            resolved.push((index, uid));
        }
    }
    if resolved.is_empty() {
        return Ok(0);
    }

    let extension_path = sidecar_path(db_path);
    let mut extensions = load_extensions_strict(&extension_path)?.unwrap_or_default();
    for (index, destination_uid) in &resolved {
        let destination = extensions.entry(destination_uid.clone()).or_default();
        for (key, value) in &journal.entries[*index].properties {
            destination
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
    write_extension_store_durable(&extension_path, &extensions)?;

    let resolved_indexes: BTreeSet<_> = resolved.iter().map(|(index, _)| *index).collect();
    let remaining: Vec<_> = journal
        .entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| (!resolved_indexes.contains(&index)).then_some(entry))
        .collect();
    if remaining.is_empty() {
        nestweaver_store::durable_sidecar::remove_file_durable_if_exists(&path).map_err(
            |error| {
                anyhow::anyhow!(
                    "durably remove extension handoff journal {}: {error}",
                    path.display()
                )
            },
        )?;
    } else {
        write_extension_handoff_journal(&path, remaining)?;
    }
    Ok(resolved.len())
}

/// Outcome of [`abort_instance_extension_migration`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortMigrationOutcome {
    /// No pending migration journal existed — nothing to do.
    NothingToAbort,
    /// A `Prepared` journal (no graph mutation had happened) was removed cleanly.
    AbortedPrepared,
    /// A `graph_applied`/`reconciled` journal was force-discarded; the graph
    /// mutation itself remains and may need manual reconciliation.
    ForceDiscardedApplied,
    /// An unreadable/unparseable journal was force-discarded. Its phase is
    /// unknown: the graph may or may not have been mutated, so manual
    /// reconciliation may be needed.
    ForceDiscardedUnknownPhase,
}

/// Operator recovery (offline): clear a wedged instance-migration journal so the
/// daemon can boot (nw-091 / Bug 3B). A `Prepared` journal is removed cleanly (no
/// graph mutation happened). A `graph_applied`/`reconciled` journal is refused
/// unless `force`, because the graph was already mutated and the correct action
/// is forward completion (re-run the merge — which daemon boot now self-heals);
/// `force` discards the journal regardless, leaving the graph as-is.
///
/// A journal that fails to parse/validate wedges daemon boot exactly like a
/// valid one but carries no trustworthy phase information: without
/// `force` the abort refuses and says so; with `force` the corrupt journal is
/// discarded with a loud warning, the outcome reports the phase as unknown
/// (`ForceDiscardedUnknownPhase`), and the operator reconciles manually.
pub fn abort_instance_extension_migration(
    db_path: &Path,
    force: bool,
) -> Result<AbortMigrationOutcome, anyhow::Error> {
    let pending = match pending_instance_extension_migration(db_path) {
        Ok(pending) => pending,
        Err(error) => {
            let journal_path = instance_extension_migration_journal_path(db_path);
            if !force || !journal_path.exists() {
                return Err(error.context(format!(
                    "instance-migration journal {} could not be read; abort needs a parseable \
                     journal to know whether the graph was mutated — re-run with --force to \
                     discard it and reconcile manually",
                    journal_path.display()
                )));
            }
            eprintln!(
                "warning: force-discarding unreadable instance-migration journal {} \
                 (phase unknown — the graph may or may not have been mutated; reconcile \
                 manually): {error:#}",
                journal_path.display()
            );
            nestweaver_store::durable_sidecar::remove_file_durable_if_exists(&journal_path)
                .map_err(|error| {
                    anyhow::anyhow!(
                        "durably remove migration journal {}: {error}",
                        journal_path.display()
                    )
                })?;
            return Ok(AbortMigrationOutcome::ForceDiscardedUnknownPhase);
        }
    };
    if !pending.is_active() {
        return Ok(AbortMigrationOutcome::NothingToAbort);
    }
    let graph_applied = pending.graph_applied();
    if graph_applied && !force {
        anyhow::bail!(
            "instance migration is past graph mutation (phase graph-applied); aborting would \
             leave the graph half-migrated. Restart the daemon (boot self-heals a re-runnable \
             merge), or pass --force to discard the journal and reconcile manually."
        );
    }
    // The handoff journal is a shared, multi-operation forward-recovery queue.
    // Aborting this migration is not authorization to discard any of those
    // authored entries, including entries for this operation after graph
    // mutation. The migration journal is therefore the only abort commit
    // marker and the only sidecar removed here.
    let journal_path = instance_extension_migration_journal_path(db_path);
    nestweaver_store::durable_sidecar::remove_file_durable_if_exists(&journal_path).map_err(
        |error| {
            anyhow::anyhow!(
                "durably remove migration journal {}: {error}",
                journal_path.display()
            )
        },
    )?;
    Ok(if graph_applied {
        AbortMigrationOutcome::ForceDiscardedApplied
    } else {
        AbortMigrationOutcome::AbortedPrepared
    })
}

fn is_shared_finalizer_graph_uid(uid: &str) -> bool {
    // Only canonical instance-derived UIDs are safe for broad liveness
    // cleanup. Prefix-shaped application keys (for example
    // `note:vlt:unrelated:...`) are intentionally opaque metadata and must
    // survive a merge or restart even when no graph node currently matches.
    !uid.starts_with("proj:") && parse_instance_migration_uid(uid).is_ok()
}

fn protected_migration_source_uids(db_path: &Path) -> Result<BTreeSet<String>, anyhow::Error> {
    let path = instance_extension_migration_journal_path(db_path);
    Ok(load_instance_extension_migration_journal(&path)?
        .into_iter()
        .flat_map(|journal| journal.mappings.into_iter())
        .map(|mapping| mapping.source_uid)
        .collect())
}

/// Refuse to publish a JS/TS replacement that reuses an annotated UID for
/// another declaration. Properties are keyed by UID, so an ordinary upsert
/// would otherwise attach them to whichever declaration inherited that UID.
pub(crate) fn verify_annotated_symbol_replacements(
    graph: &nestweaver_store::GraphStore,
    replacements: impl Iterator<Item = (String, nestweaver_schema::SymbolKind, Option<String>)>,
) -> Result<(), anyhow::Error> {
    let mut replacements = replacements.peekable();
    if replacements.peek().is_none() {
        return Ok(());
    }
    let Some(db_path) = graph.db_path() else {
        return Ok(());
    };
    let Some(extensions) = load_extensions_strict(&sidecar_path(db_path))? else {
        return Ok(());
    };
    let mut annotated = HashMap::new();
    for (uid, kind, canonical_id) in replacements {
        if extensions
            .get(&uid)
            .is_some_and(|properties| !properties.is_empty())
        {
            annotated.insert(uid, (kind, canonical_id));
        }
    }
    if annotated.is_empty() {
        return Ok(());
    }
    let mut uids: Vec<_> = annotated.keys().cloned().collect();
    uids.sort_unstable();
    for previous in graph.lookup_symbols_by_uids(&uids)? {
        let (kind, canonical_id) = &annotated[&previous.uid];
        anyhow::ensure!(
            previous.kind == *kind
                && previous
                    .canonical_id
                    .as_ref()
                    .is_none_or(|old| Some(old) == canonical_id.as_ref()),
            "index kept the previous graph because {} would reuse annotated symbol {} for a different declaration",
            previous.file_path,
            previous.uid,
        );
    }
    Ok(())
}

pub(crate) fn js_ts_symbol_replacement(
    symbol: &nestweaver_schema::Symbol,
) -> Option<(String, nestweaver_schema::SymbolKind, Option<String>)> {
    matches!(
        nestweaver_parser::detect_language(Path::new(&symbol.file_path)),
        Some(nestweaver_schema::Language::JavaScript | nestweaver_schema::Language::TypeScript)
    )
    .then(|| (symbol.uid.clone(), symbol.kind, symbol.canonical_id.clone()))
}

/// Load the query-visible extension view. Graph-shaped UIDs are returned only
/// while their authoritative graph nodes are live; application-owned keys
/// that are not graph UIDs remain supported.
pub fn load_live_extensions(
    graph: &nestweaver_store::GraphStore,
    db_path: &Path,
) -> Result<ExtensionStore, anyhow::Error> {
    let mut extensions = load_extensions_strict(&sidecar_path(db_path))?.unwrap_or_default();
    let live = graph.live_graph_node_uids()?;
    // A reminted File/Service/Symbol may not exist until the requested
    // post-merge re-index. Keep its pending handoff metadata visible under
    // the predicted UID while that durable handoff waits for publication.
    let pending_handoffs =
        load_extension_handoff_journal(&extension_handoff_journal_path(db_path))?
            .map(|journal| {
                journal
                    .entries
                    .into_iter()
                    .map(|entry| (entry.predicted_destination_uid, entry.properties))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
    let pending_destinations: BTreeSet<String> = pending_handoffs
        .iter()
        .map(|(uid, _)| uid.clone())
        .collect();
    for (uid, properties) in pending_handoffs {
        let destination = extensions.entry(uid).or_default();
        for (key, value) in properties {
            destination.entry(key).or_insert(value);
        }
    }
    extensions.retain(|uid, _| {
        !is_shared_finalizer_graph_uid(uid)
            || live.contains(uid)
            || pending_destinations.contains(uid)
    });
    Ok(extensions)
}

/// Durably remove extension entries whose shared-finalizer graph UID no longer
/// exists. Project metadata is reconciled by its transaction-aware targeted
/// deletion path. Sources owned by an unfinished instance-migration journal
/// are retained so the migration finalizer can stage or publish their metadata
/// after a crash.
pub fn reconcile_extension_liveness(
    graph: &nestweaver_store::GraphStore,
    db_path: &Path,
) -> Result<usize, anyhow::Error> {
    let path = sidecar_path(db_path);
    let Some(mut extensions) = load_extensions_strict(&path)? else {
        return Ok(0);
    };

    // nw-119: `live_graph_node_uids` enumerates every node in the graph, and it
    // runs synchronously before the daemon binds its socket. Measured on a
    // 5.6 GB production graph it cost 41.6s of a 53.9s boot — 77% of the time a
    // client spends waiting, and the reason boot repeatedly blew past the
    // timeout raised by nw-114. The existing early-out only fires when the
    // sidecar is ABSENT, so a 2 KB extensions file was paying for a full-graph
    // scan on every start.
    //
    // The scan is only ever consulted for keys where
    // `is_shared_finalizer_graph_uid` holds: the retain below keeps every other
    // key unconditionally via its first clause. So when no key qualifies, the
    // result is identical to doing nothing, and skipping the walk is an
    // equivalence rather than an approximation. Falls through to the same
    // durable directory sync the `removed == 0` path performs.
    let needs_liveness_scan = extensions
        .keys()
        .any(|uid| is_shared_finalizer_graph_uid(uid));
    let (live, protected) = if needs_liveness_scan {
        (
            graph.live_graph_node_uids()?,
            protected_migration_source_uids(db_path)?,
        )
    } else {
        (Default::default(), Default::default())
    };

    let before = extensions.len();
    extensions.retain(|uid, _| {
        !is_shared_finalizer_graph_uid(uid) || live.contains(uid) || protected.contains(uid)
    });
    let removed = before - extensions.len();
    if removed > 0 {
        write_extension_store_durable(&path, &extensions)?;
    } else {
        nestweaver_store::durable_sidecar::sync_parent_directory_durable(&path).map_err(
            |error| {
                anyhow::anyhow!(
                    "confirm extension liveness sidecar {}: {error}",
                    path.display()
                )
            },
        )?;
    }
    Ok(removed)
}

/// Remove extension metadata for graph roots that a deletion finalizer has
/// already proven absent. Unlike broad liveness reconciliation, this method
/// also removes non-canonical descendants (notes, headings, sections, and
/// tags) whose UIDs intentionally do not carry the instance-migration shape.
///
/// The root is checked against the live graph before any sidecar mutation. A
/// rollback or an ambiguous deletion therefore leaves its metadata intact.
/// Descendants are scoped by the exact proven root UID; similarly-shaped
/// application keys under another root remain untouched.
pub fn reconcile_deleted_extension_uids(
    graph: &nestweaver_store::GraphStore,
    db_path: &Path,
    deleted_uids: &[String],
) -> Result<usize, anyhow::Error> {
    if deleted_uids.is_empty() {
        return Ok(0);
    }
    let live = graph.live_graph_node_uids()?;
    let protected = protected_migration_source_uids(db_path)?;
    let mut scopes: Vec<(String, Vec<String>)> = Vec::new();
    for root_uid in deleted_uids {
        // A caller may pass a stale or legacy identifier that is not a graph
        // root we can safely scope. Broad liveness reconciliation remains the
        // fallback for those opaque keys; targeted cleanup simply ignores it.
        let Ok(parsed) = parse_instance_migration_uid(root_uid) else {
            continue;
        };
        // A caller may have observed a deletion before a rollback became
        // visible. Never remove metadata while the authoritative root is
        // still present.
        if live.contains(root_uid) {
            continue;
        }
        let mut prefixes = Vec::new();
        match parsed.kind() {
            "Repo" => {
                prefixes.extend([
                    format!("file:{root_uid}:"),
                    format!("svc:{root_uid}:"),
                    format!("sym:{root_uid}:"),
                ]);
            }
            "Vault" => {
                prefixes.extend([
                    format!("note:{root_uid}:"),
                    format!("head:note:{root_uid}:"),
                    format!("sec:note:{root_uid}:"),
                    format!("tag:{root_uid}:"),
                ]);
            }
            "Project" | "File" | "Service" | "Symbol" => {}
            _ => {}
        }
        scopes.push((root_uid.clone(), prefixes));
    }
    if scopes.is_empty() {
        return Ok(0);
    }

    let path = sidecar_path(db_path);
    let Some(mut extensions) = load_extensions_strict(&path)? else {
        return Ok(0);
    };
    let before = extensions.len();
    extensions.retain(|uid, _| {
        if protected.contains(uid) {
            return true;
        }
        !scopes.iter().any(|(root_uid, prefixes)| {
            uid == root_uid || prefixes.iter().any(|prefix| uid.starts_with(prefix))
        })
    });
    let removed = before - extensions.len();
    if removed > 0 {
        write_extension_store_durable(&path, &extensions)?;
    } else {
        nestweaver_store::durable_sidecar::sync_parent_directory_durable(&path).map_err(
            |error| {
                anyhow::anyhow!(
                    "confirm targeted extension liveness sidecar {}: {error}",
                    path.display()
                )
            },
        )?;
    }
    Ok(removed)
}

/// Remove exactly one UID from the extension sidecar and durably publish the
/// replacement. Missing sidecars and missing UIDs are confirmed no-ops.
///
/// Unlike [`load_extensions`], this mutation path is strict: unreadable or
/// malformed input is returned as an error so cleanup can never overwrite
/// unrelated metadata with an empty map.
pub fn remove_extension_uid_durable(db_path: &Path, uid: &str) -> Result<bool, anyhow::Error> {
    let path = sidecar_path(db_path);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "read extension sidecar {}: {error}",
                path.display()
            ));
        }
    };
    let mut store: ExtensionStore = serde_json::from_str(&content)
        .map_err(|error| anyhow::anyhow!("parse extension sidecar {}: {error}", path.display()))?;
    if store.remove(uid).is_none() {
        // A prior atomic replacement may have reached the canonical path but
        // failed its final parent-directory sync. Re-syncing the namespace on
        // an already-absent retry confirms that replacement without rewriting
        // unrelated metadata.
        nestweaver_store::durable_sidecar::sync_parent_directory_durable(&path).map_err(
            |error| {
                anyhow::anyhow!(
                    "confirm durable extension metadata state for {uid} in {}: {error}",
                    path.display()
                )
            },
        )?;
        return Ok(false);
    }

    let json = serialize_extension_store(&store)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(&path, |file| file.write_all(&json))
        .map_err(|error| {
            anyhow::anyhow!(
                "durably remove extension metadata for {uid} from {}: {error}",
                path.display()
            )
        })?;
    Ok(true)
}

/// Remove exactly ONE key from ONE uid in the extension sidecar and durably
/// publish the replacement. Returns `true` when a key was removed; a missing
/// sidecar, uid or key is a confirmed no-op.
///
/// [`remove_extension_uid_durable`] already existed but removes ALL of a uid's
/// properties and is reachable only from daemon reindex / UID-remap /
/// project-teardown paths — so the durable read-modify-write machinery was
/// proven while no user or agent could unset a single property (nw-281b).
/// `set_extension` requires `value`, so not even a null-set was expressible.
///
/// Strict on malformed input for the same reason as its sibling: a cleanup must
/// never overwrite unrelated metadata with an empty map.
fn extension_replacement_error(context: String, error: std::io::Error) -> anyhow::Error {
    if nestweaver_store::durable_sidecar::is_post_replace_sync_failure(&error) {
        anyhow::anyhow!(
            "{context}: {error}; the change may already have been applied; re-read with query_extensions before retrying"
        )
    } else {
        anyhow::anyhow!("{context}: {error}")
    }
}

pub fn remove_extension_key_durable(
    db_path: &Path,
    uid: &str,
    key: &str,
) -> Result<bool, anyhow::Error> {
    let path = sidecar_path(db_path);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "read extension sidecar {}: {error}",
                path.display()
            ));
        }
    };
    let mut store: ExtensionStore = serde_json::from_str(&content)
        .map_err(|error| anyhow::anyhow!("parse extension sidecar {}: {error}", path.display()))?;
    let Some(properties) = store.get_mut(uid) else {
        return Ok(false);
    };
    if properties.remove(key).is_none() {
        return Ok(false);
    }
    // An empty property map is indistinguishable from an absent uid to every
    // reader, so do not leave one behind for `query_extensions` to enumerate.
    if properties.is_empty() {
        store.remove(uid);
    }

    let json = serialize_extension_store(&store)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(&path, |file| file.write_all(&json))
        .map_err(|error| {
            extension_replacement_error(
                format!(
                    "durably remove extension key {key} for {uid} from {}",
                    path.display()
                ),
                error,
            )
        })?;
    Ok(true)
}

/// Outcome of [`remove_extension_key_by_uid_digest_durable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UidDigestRemoval {
    /// The one oversized entry the digest names had the key; it is removed and
    /// the replacement is durably published.
    Removed,
    /// No oversized entry matches the digest, or the matching entry does not
    /// carry the key. Nothing was written.
    Absent,
    /// More than one oversized uid hashes to the digest. Nothing was written.
    Ambiguous,
}

/// Whether `digest` has the shape [`uid_digest`] produces: 64 lowercase hex
/// characters.
pub fn is_uid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The handle `query_extensions` lists for a legacy oversized uid: the
/// lowercase BLAKE3 hex of its bytes.
pub fn uid_digest(uid: &str) -> String {
    crate::hash::blake3_hex(uid)
}

/// Remove ONE key from the single legacy oversized uid whose [`uid_digest`]
/// equals `digest`.
///
/// Collision- and stale-safe by construction: the digest must equal the full
/// 64-hex BLAKE3 of an entry whose uid is over [`MAX_EXTENSION_UID_BYTES`] (an
/// ordinary uid is never addressable this way), a prefix never matches, a
/// digest that names nothing deletes nothing, and more than one match refuses.
pub fn remove_extension_key_by_uid_digest_durable(
    db_path: &Path,
    digest: &str,
    key: &str,
) -> Result<UidDigestRemoval, anyhow::Error> {
    if !is_uid_digest(digest) {
        return Ok(UidDigestRemoval::Absent);
    }
    let path = sidecar_path(db_path);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(UidDigestRemoval::Absent);
        }
        Err(error) => {
            return Err(anyhow::anyhow!(
                "read extension sidecar {}: {error}",
                path.display()
            ));
        }
    };
    let mut store: ExtensionStore = serde_json::from_str(&content)
        .map_err(|error| anyhow::anyhow!("parse extension sidecar {}: {error}", path.display()))?;
    let mut matches = store
        .keys()
        .filter(|uid| uid.len() > MAX_EXTENSION_UID_BYTES && uid_digest(uid) == digest);
    let Some(uid) = matches.next().cloned() else {
        return Ok(UidDigestRemoval::Absent);
    };
    if matches.next().is_some() {
        return Ok(UidDigestRemoval::Ambiguous);
    }
    let Some(properties) = store.get_mut(&uid) else {
        return Ok(UidDigestRemoval::Absent);
    };
    if properties.remove(key).is_none() {
        return Ok(UidDigestRemoval::Absent);
    }
    if properties.is_empty() {
        store.remove(&uid);
    }
    let json = serialize_extension_store(&store)?;
    nestweaver_store::durable_sidecar::atomic_replace_file(&path, |file| file.write_all(&json))
        .map_err(|error| {
            extension_replacement_error(
                format!(
                    "durably remove extension key {key} for uid digest {digest} from {}",
                    path.display()
                ),
                error,
            )
        })?;
    Ok(UidDigestRemoval::Removed)
}

/// How `unset_extension` addresses the entry to remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsetTarget {
    /// An exact uid (any length: a legacy oversized uid stays removable).
    Uid(String),
    /// The [`uid_digest`] of a legacy oversized uid, as listed by
    /// `query_extensions`.
    UidDigest(String),
}

impl UnsetTarget {
    /// Read the target from `unset_extension` arguments: exactly one of `uid`
    /// and `uid_digest`. The error names the problem for a caller.
    pub fn from_args(args: &serde_json::Value) -> Result<Self, String> {
        let uid = args.get("uid");
        let digest = args.get("uid_digest");
        match (uid, digest) {
            (Some(_), Some(_)) => {
                Err("provide exactly one of 'uid' and 'uid_digest', not both".into())
            }
            (None, None) => Err("provide either 'uid' or 'uid_digest'".into()),
            (Some(uid), None) => uid
                .as_str()
                .map(|uid| Self::Uid(uid.to_string()))
                .ok_or_else(|| "'uid' must be a string".to_string()),
            (None, Some(digest)) => {
                let digest = digest
                    .as_str()
                    .ok_or_else(|| "'uid_digest' must be a string".to_string())?;
                if is_uid_digest(digest) {
                    Ok(Self::UidDigest(digest.to_string()))
                } else {
                    Err("'uid_digest' must be 64 lowercase hex characters".into())
                }
            }
        }
    }
}

/// Why [`unset_extension_durable`] did not produce a response.
#[derive(Debug, thiserror::Error)]
pub enum UnsetExtensionError {
    /// More than one oversized uid matched the digest; nothing was deleted.
    #[error("'uid_digest' matches more than one legacy entry; nothing was removed")]
    Ambiguous,
    /// The sidecar could not be read or durably rewritten.
    #[error("{0:#}")]
    Storage(anyhow::Error),
}

/// Perform `unset_extension` and build its bounded response: the one body
/// shared by the daemon handler and the in-process MCP fallback, so the two
/// routes cannot drift. The response carries `removed`/`status` and never
/// echoes an over-limit uid.
pub fn unset_extension_durable(
    db_path: &Path,
    target: &UnsetTarget,
    key: &str,
) -> Result<serde_json::Value, UnsetExtensionError> {
    match target {
        UnsetTarget::Uid(uid) => {
            let removed = remove_extension_key_durable(db_path, uid, key)
                .map_err(UnsetExtensionError::Storage)?;
            Ok(unset_extension_response(uid, key, removed))
        }
        UnsetTarget::UidDigest(digest) => {
            let removed = match remove_extension_key_by_uid_digest_durable(db_path, digest, key)
                .map_err(UnsetExtensionError::Storage)?
            {
                UidDigestRemoval::Removed => true,
                UidDigestRemoval::Absent => false,
                UidDigestRemoval::Ambiguous => return Err(UnsetExtensionError::Ambiguous),
            };
            Ok(unset_extension_by_digest_response(digest, key, removed))
        }
    }
}

/// Longest extension property key, in bytes.
pub const MAX_EXTENSION_KEY_BYTES: usize = 256;
/// Largest extension property value, in serialized JSON bytes. The sidecar is
/// rewritten whole on every set, so one unbounded value (20 MB was accepted)
/// made every later write and read of every property pay for it.
pub const MAX_EXTENSION_VALUE_BYTES: usize = 64 * 1024;
/// Deepest array/object nesting an extension value may have. The sidecar
/// wraps each value two levels deeper (`{uid: {key: value}}`), and
/// `serde_json` refuses to parse past 128 levels, so a value near that depth
/// would be written fine and then make the whole sidecar unreadable.
pub const MAX_EXTENSION_VALUE_DEPTH: usize = 64;

/// Array/object nesting depth of `value` (a scalar is 0).
fn json_nesting_depth(value: &serde_json::Value) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(value, 0usize)];
    while let Some((value, depth)) = stack.pop() {
        match value {
            serde_json::Value::Array(items) => {
                deepest = deepest.max(depth + 1);
                stack.extend(items.iter().map(|child| (child, depth + 1)));
            }
            serde_json::Value::Object(map) => {
                deepest = deepest.max(depth + 1);
                stack.extend(map.values().map(|child| (child, depth + 1)));
            }
            _ => {}
        }
    }
    deepest
}

/// A character that renders as nothing or as a line break: a Unicode format
/// character (general category `Cf`), plus the blank-rendering fillers and
/// the line/paragraph separators that are not `Cf` (nw-9j7f): Hangul fillers
/// (U+115F, U+1160, U+3164, U+FFA0), the Braille blank (U+2800), the Khmer
/// inherent vowels (U+17B4, U+17B5) and U+2028/U+2029 (`Zl`/`Zp`).
///
/// The bidi controls among the format characters (U+202A–U+202E, U+2066–U+2069, U+200E/F,
/// U+061C) reorder how the surrounding text displays, so a uid holding one
/// can render as a different uid. `char::is_control` covers only `Cc`.
///
/// U+200C/U+200D (ZWNJ/ZWJ) are left out on purpose: they are part of
/// correct spelling in several scripts and of emoji sequences, so a real
/// file path — and the uid derived from it — can carry them.
fn is_disallowed_invisible_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'
            | '\u{200E}'..='\u{200F}'
            | '\u{2028}'..='\u{2029}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

/// A character in one of the main combining-mark blocks.
fn is_combining_mark(c: char) -> bool {
    matches!(
        c,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

/// Refuse an extension property the sidecar should not hold: an empty, blank,
/// over-long, control-character or invisible-format-character key, or an
/// over-large value. Checked before the sidecar is loaded, so a refusal writes
/// nothing.
pub fn validate_extension_property(key: &str, value: &serde_json::Value) -> Result<(), String> {
    refuse_blank("key", key)?;
    if key.len() > MAX_EXTENSION_KEY_BYTES {
        return Err(format!(
            "'key' is {} bytes; the maximum is {MAX_EXTENSION_KEY_BYTES}",
            key.len()
        ));
    }
    if let Some(c) = key.chars().find(|c| c.is_control()) {
        return Err(format!(
            "'key' must not contain control characters (found {})",
            c.escape_unicode()
        ));
    }
    // nw-1083: the same invisible-character rule as a uid. Applied on set only
    // (`validate_extension_write`); unset and query must stay able to name an
    // odd key written earlier.
    if let Some(c) = key.chars().find(|c| is_disallowed_invisible_char(*c)) {
        return Err(format!(
            "'key' must not contain invisible, separator or bidi characters (found {})",
            c.escape_unicode()
        ));
    }
    // nw-9j7f: a key that opens with a combining mark renders as a bare mark.
    // A uid always opens with an ASCII scheme, so this rule is key-only.
    if key.chars().next().is_some_and(is_combining_mark) {
        return Err(
            "'key' must not start with a combining mark (it would render as a bare mark)"
                .to_string(),
        );
    }
    let value_bytes = serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
    if value_bytes > MAX_EXTENSION_VALUE_BYTES {
        return Err(format!(
            "'value' is {value_bytes} bytes of JSON; the maximum is {MAX_EXTENSION_VALUE_BYTES}"
        ));
    }
    let depth = json_nesting_depth(value);
    if depth > MAX_EXTENSION_VALUE_DEPTH {
        return Err(format!(
            "'value' nests {depth} levels deep; the maximum is {MAX_EXTENSION_VALUE_DEPTH}"
        ));
    }
    Ok(())
}

/// Longest node UID an extension may be written under, in bytes. Real graph
/// UIDs are well under 300 bytes; a 2 MB UID used to be accepted, after which
/// every `query_extensions` answer that listed it overflowed the MCP output
/// budget.
pub const MAX_EXTENSION_UID_BYTES: usize = 1024;
/// Most distinct nodes the sidecar may annotate. The sidecar is rewritten
/// whole on every write, so its size is a per-write cost.
pub const MAX_EXTENSION_NODES: usize = 100_000;
/// Most properties one node may carry.
pub const MAX_EXTENSION_PROPERTIES_PER_NODE: usize = 256;
/// Largest serialized sidecar a write may produce.
pub const MAX_EXTENSION_SIDECAR_BYTES: usize = 32 * 1024 * 1024;

/// Keys NestWeaver itself writes into the sidecar. `set_extension` and
/// `unset_extension` refuse them: overwriting `last_indexed_at` with a
/// non-timestamp, or removing it, corrupted `brain status`'s per-vault
/// staleness, which reads it back (`get_last_indexed_at`).
pub const RESERVED_EXTENSION_KEYS: &[&str] = &["last_indexed_at"];

/// An empty or whitespace-only `uid` or `key`: the one blank check both share.
fn refuse_blank(name: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("'{name}' must not be empty"));
    }
    if value.trim().is_empty() {
        return Err(format!("'{name}' must not be only whitespace"));
    }
    Ok(())
}

/// Refuse a UID no extension should be written under: empty or only
/// whitespace, over [`MAX_EXTENSION_UID_BYTES`], or containing a control
/// character or an invisible format/bidi character
/// (see [`is_disallowed_invisible_char`]).
///
/// The UID is NOT required to name a live graph node. That is deliberate and
/// documented on [`load_live_extensions`]: application-owned keys that are not
/// graph UIDs, and graph-shaped keys whose node is absent until the next
/// index, are supported metadata and must survive a merge or restart.
pub fn validate_extension_uid(uid: &str) -> Result<(), String> {
    refuse_blank("uid", uid)?;
    if uid.len() > MAX_EXTENSION_UID_BYTES {
        return Err(format!(
            "'uid' is {} bytes; the maximum is {MAX_EXTENSION_UID_BYTES}",
            uid.len()
        ));
    }
    if let Some(c) = uid.chars().find(|c| c.is_control()) {
        return Err(format!(
            "'uid' must not contain control characters (found {})",
            c.escape_unicode()
        ));
    }
    if let Some(c) = uid.chars().find(|c| is_disallowed_invisible_char(*c)) {
        return Err(format!(
            "'uid' must not contain invisible, separator or bidi characters (found {})",
            c.escape_unicode()
        ));
    }
    Ok(())
}

/// Refuse a key NestWeaver owns (see [`RESERVED_EXTENSION_KEYS`]).
pub fn refuse_reserved_extension_key(key: &str) -> Result<(), String> {
    if RESERVED_EXTENSION_KEYS.contains(&key) {
        return Err(format!(
            "'key' '{key}' is reserved: NestWeaver maintains it itself and it cannot be set or \
             unset through extensions"
        ));
    }
    Ok(())
}

/// Every check a user/agent `set_extension` must pass before the sidecar is
/// loaded: UID shape, reserved key, key shape and value size.
pub fn validate_extension_write(
    uid: &str,
    key: &str,
    value: &serde_json::Value,
) -> Result<(), String> {
    validate_extension_uid(uid)?;
    validate_extension_property(key, value)?;
    refuse_reserved_extension_key(key)
}

/// [`set_property`] for user/agent writes: refuses a write that would push the
/// sidecar past [`MAX_EXTENSION_NODES`] or a node past
/// [`MAX_EXTENSION_PROPERTIES_PER_NODE`]. Overwriting an existing key is
/// always allowed. Nothing is changed on refusal.
pub fn set_property_capped(
    store: &mut ExtensionStore,
    uid: &str,
    key: &str,
    value: serde_json::Value,
) -> Result<(), String> {
    match store.get(uid) {
        None if store.len() >= MAX_EXTENSION_NODES => {
            return Err(format!(
                "the extension sidecar already annotates {} nodes, the maximum is \
                 {MAX_EXTENSION_NODES}; unset unused properties first",
                store.len()
            ));
        }
        Some(properties)
            if !properties.contains_key(key)
                && properties.len() >= MAX_EXTENSION_PROPERTIES_PER_NODE =>
        {
            return Err(format!(
                "node already carries {} extension properties, the maximum is \
                 {MAX_EXTENSION_PROPERTIES_PER_NODE}; unset unused properties first",
                properties.len()
            ));
        }
        _ => {}
    }
    set_property(store, uid, key, value);
    Ok(())
}

/// The sidecar's on-disk bytes: compact JSON.
///
/// It was pretty-printed, which indents every nested level on its own line:
/// a 60,601-byte value nested 100 deep (under [`MAX_EXTENSION_VALUE_BYTES`],
/// which measures compact JSON) became 6.49 MB on disk, so five such writes
/// exhausted the shared [`MAX_EXTENSION_SIDECAR_BYTES`] for every caller and
/// each write rewrote megabytes. Compact output keeps the sidecar within a
/// few bytes of the sum of what the per-value cap measured. Every reader
/// parses JSON, so a pretty sidecar written by an older version still loads.
fn serialize_extension_store(store: &ExtensionStore) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(store)
}

/// Serialize the sidecar for a user/agent write, refusing one larger than
/// [`MAX_EXTENSION_SIDECAR_BYTES`]. Pair with [`write_extensions_serialized`]
/// so the sidecar is serialized once.
pub fn serialize_extensions_capped(store: &ExtensionStore) -> Result<Vec<u8>, String> {
    let bytes = serialize_extension_store(store)
        .map_err(|error| format!("serialize extension sidecar: {error}"))?;
    if bytes.len() > MAX_EXTENSION_SIDECAR_BYTES {
        return Err(format!(
            "this write would grow the extension sidecar to {} bytes; the maximum is \
             {MAX_EXTENSION_SIDECAR_BYTES}. Unset unused properties first",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Durably replace the sidecar with bytes from
/// [`serialize_extensions_capped`].
pub fn write_extensions_serialized(db_path: &Path, bytes: &[u8]) -> Result<(), anyhow::Error> {
    let path = sidecar_path(db_path);
    nestweaver_store::durable_sidecar::atomic_replace_file(&path, |file| file.write_all(bytes))
        .map_err(|error| {
            extension_replacement_error(
                format!("durably replace extension sidecar {}", path.display()),
                error,
            )
        })
}

/// Largest value a write response echoes back. A larger value (up to
/// [`MAX_EXTENSION_VALUE_BYTES`]) is acknowledged by size instead, so a
/// committed write can never be reported as failed because its own echo
/// overflowed the MCP output budget.
pub const MAX_EXTENSION_VALUE_ECHO_BYTES: usize = 1024;

/// The response body of a committed `set_extension`.
pub fn set_extension_response(
    uid: &str,
    key: &str,
    value: &serde_json::Value,
) -> serde_json::Value {
    let value_bytes = serde_json::to_vec(value).map_or(0, |bytes| bytes.len());
    let mut response = serde_json::json!({
        "uid": uid,
        "key": key,
        "status": "saved",
    });
    if value_bytes <= MAX_EXTENSION_VALUE_ECHO_BYTES {
        response["value"] = value.clone();
    } else {
        response["value_bytes"] = serde_json::json!(value_bytes);
        response["value_echo_omitted"] = serde_json::json!(true);
    }
    response
}

/// The response body of a committed (or confirmed-absent) `unset_extension`.
///
/// Echoes `uid` and `key` only while they are within their length limits, so a
/// removal that already happened can never be reported as a failure because
/// its own echo overflowed the MCP output budget. An over-limit uid is
/// acknowledged by `uid_bytes` + `uid_digest` (the same handle
/// `query_extensions` lists) and `uid_echo_omitted`. `removed` and `status`
/// always carry the commit outcome.
pub fn unset_extension_response(uid: &str, key: &str, removed: bool) -> serde_json::Value {
    let mut response = unset_extension_outcome(key, removed);
    if uid.len() <= MAX_EXTENSION_UID_BYTES {
        response["uid"] = serde_json::json!(uid);
    } else {
        response["uid_bytes"] = serde_json::json!(uid.len());
        response["uid_digest"] = serde_json::json!(uid_digest(uid));
        response["uid_echo_omitted"] = serde_json::json!(true);
    }
    response
}

/// The `unset_extension` response when the entry was addressed by `uid_digest`
/// rather than by `uid`; the uid itself is never known to, or echoed by, the
/// caller.
pub fn unset_extension_by_digest_response(
    digest: &str,
    key: &str,
    removed: bool,
) -> serde_json::Value {
    let mut response = unset_extension_outcome(key, removed);
    response["uid_digest"] = serde_json::json!(digest);
    response
}

fn unset_extension_outcome(key: &str, removed: bool) -> serde_json::Value {
    let mut response = serde_json::json!({
        "removed": removed,
        "status": if removed { "removed" } else { "absent" },
    });
    if key.len() <= MAX_EXTENSION_KEY_BYTES {
        response["key"] = serde_json::json!(key);
    } else {
        response["key_bytes"] = serde_json::json!(key.len());
        response["key_echo_omitted"] = serde_json::json!(true);
    }
    response
}

/// Make an extension view safe to deliver: entries whose UID is over
/// [`MAX_EXTENSION_UID_BYTES`] (written before that limit existed) are
/// dropped and counted, and any value over [`MAX_EXTENSION_VALUE_BYTES`] is
/// replaced by `{"value_omitted": true, "value_bytes": N}`. Without this one
/// legacy 2 MB UID made every key/value `query_extensions` call fail.
///
/// Returns how many entries were dropped.
pub fn bound_extension_entries(
    entries: &mut Vec<(String, HashMap<String, serde_json::Value>)>,
) -> usize {
    let before = entries.len();
    entries.retain(|(uid, _)| uid.len() <= MAX_EXTENSION_UID_BYTES);
    for (_, properties) in entries.iter_mut() {
        bound_extension_properties(properties);
    }
    before - entries.len()
}

/// Replace oversized values in one node's properties; see
/// [`bound_extension_entries`].
pub fn bound_extension_properties(properties: &mut HashMap<String, serde_json::Value>) {
    properties.retain(|key, _| key.len() <= MAX_EXTENSION_KEY_BYTES);
    for value in properties.values_mut() {
        let bytes = serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
        if bytes > MAX_EXTENSION_VALUE_BYTES {
            *value = serde_json::json!({ "value_omitted": true, "value_bytes": bytes });
        }
    }
}

/// Most oversized legacy entries `query_extensions` lists handles for.
const MAX_OVERSIZED_HANDLES: usize = 20;
/// Most keys listed per oversized entry handle.
const MAX_OVERSIZED_HANDLE_KEYS: usize = 8;
/// Longest key listed on an oversized entry handle, in bytes.
const MAX_OVERSIZED_HANDLE_KEY_BYTES: usize = 64;
/// Leading characters of an oversized uid shown on its handle.
const OVERSIZED_UID_PREFIX_CHARS: usize = 64;

/// Bounded, collision-safe handles for the entries
/// [`bound_extension_entries`] is about to drop: `uid_digest` is what
/// `unset_extension` accepts, `uid_prefix` only helps a human recognise the
/// entry (two entries can share it; the digest is what tells them apart).
fn oversized_entry_handles(
    entries: &[(String, HashMap<String, serde_json::Value>)],
    queried_key: &str,
) -> Vec<serde_json::Value> {
    entries
        .iter()
        .filter(|(uid, _)| uid.len() > MAX_EXTENSION_UID_BYTES)
        .take(MAX_OVERSIZED_HANDLES)
        .map(|(uid, properties)| {
            let mut keys: Vec<&str> = properties
                .keys()
                .map(String::as_str)
                .filter(|key| key.len() <= MAX_OVERSIZED_HANDLE_KEY_BYTES)
                .collect();
            keys.sort_unstable();
            // The key the caller asked about always leads the list, so the
            // handle visibly matches the query however many keys the entry has.
            if let Some(position) = keys.iter().position(|key| *key == queried_key) {
                keys[..=position].rotate_right(1);
            }
            keys.truncate(MAX_OVERSIZED_HANDLE_KEYS);
            serde_json::json!({
                "uid_digest": uid_digest(uid),
                "uid_bytes": uid.len(),
                "uid_prefix": uid.chars().take(OVERSIZED_UID_PREFIX_CHARS).collect::<String>(),
                "keys": keys,
            })
        })
        .collect()
}

/// The `query_extensions` answer over an already-loaded extension view, shared
/// by the daemon and the in-process MCP route so the two cannot drift.
///
/// `uid` mode returns one node's properties; `key` + `value` mode returns
/// every matching node. Both are bounded with [`bound_extension_entries`], and
/// key/value mode reports `oversized_entries_omitted` when legacy entries had
/// to be dropped. A `uid` argument longer than [`MAX_EXTENSION_UID_BYTES`] is
/// echoed truncated (no such entry can be delivered anyway).
pub fn query_extensions_payload(
    extensions: &ExtensionStore,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    if let Some(uid) = args.get("uid").and_then(|value| value.as_str()) {
        if uid.len() > MAX_EXTENSION_UID_BYTES {
            let mut end = 256;
            while !uid.is_char_boundary(end) {
                end -= 1;
            }
            return Ok(serde_json::json!({
                "uid": format!("{}…", &uid[..end]),
                "uid_bytes": uid.len(),
                "uid_digest": uid_digest(uid),
                "properties": {},
            }));
        }
        let mut properties = get_all_properties(extensions, uid);
        bound_extension_properties(&mut properties);
        return Ok(serde_json::json!({
            "uid": uid,
            "properties": properties,
        }));
    }
    let key = args
        .get("key")
        .and_then(|value| value.as_str())
        .ok_or_else(|| "provide either 'uid' or both 'key' and 'value'".to_string())?;
    let value = args
        .get("value")
        .cloned()
        .ok_or_else(|| "'value' is required when 'key' is given".to_string())?;
    let mut entries: Vec<(String, HashMap<String, serde_json::Value>)> =
        query_by_property(extensions, key, &value)
            .into_iter()
            .map(|uid| {
                (
                    uid.to_string(),
                    extensions.get(uid).cloned().unwrap_or_default(),
                )
            })
            .collect();
    // Deterministic order: the store is a HashMap.
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let handles = oversized_entry_handles(&entries, key);
    let omitted = bound_extension_entries(&mut entries);
    let results: Vec<serde_json::Value> = entries
        .into_iter()
        .map(|(uid, properties)| serde_json::json!({ "uid": uid, "properties": properties }))
        .collect();
    let mut payload = serde_json::json!({
        "key": key,
        "value": value,
        "count": results.len(),
        "results": results,
    });
    if omitted > 0 {
        payload["oversized_entries_omitted"] = serde_json::json!(omitted);
        payload["oversized_entries"] = serde_json::json!(handles);
        payload["note"] = serde_json::json!(format!(
            "{omitted} matching entr{} with a UID over {MAX_EXTENSION_UID_BYTES} bytes \
             (written before that limit existed) cannot be delivered and were omitted; \
             remove one with unset_extension using its uid_digest and a key{}",
            if omitted == 1 { "y" } else { "ies" },
            if omitted > handles.len() {
                format!(" (only the first {} are listed)", handles.len())
            } else {
                String::new()
            }
        ));
    }
    Ok(payload)
}

/// Set a single property on a node. Creates the node entry if absent.
pub fn set_property(store: &mut ExtensionStore, uid: &str, key: &str, value: serde_json::Value) {
    store
        .entry(uid.to_string())
        .or_default()
        .insert(key.to_string(), value);
}

/// Get a single property for a node. Returns `None` if the node or property
/// is absent.
pub fn get_property<'a>(
    store: &'a ExtensionStore,
    uid: &str,
    key: &str,
) -> Option<&'a serde_json::Value> {
    store.get(uid)?.get(key)
}

/// Return the UIDs of all nodes whose `key` property equals `value`.
pub fn query_by_property<'a>(
    store: &'a ExtensionStore,
    key: &str,
    value: &serde_json::Value,
) -> Vec<&'a str> {
    store
        .iter()
        .filter(|(_, props)| {
            props
                .get(key)
                .is_some_and(|stored| property_matches(stored, value))
        })
        .map(|(uid, _)| uid.as_str())
        .collect()
}

/// Whether a stored property value satisfies a query value.
///
/// Exact equality, PLUS membership when the stored value is an array and the
/// query is a scalar.
///
/// nw-109: exact equality alone made key+value mode useless against real data.
/// Properties in a live sidecar are array-valued (`aliases: ["Widget","widget"]`),
/// so the only query that could ever match was one reproducing the entire array
/// verbatim, in order — meaning the obvious question, "which nodes have alias
/// Widget", had no expressible form. Membership makes the mode usable without
/// weakening exact matching: an array query still compares whole-array, so
/// `["Widget","widget"]` matches only that exact array.
///
/// nw-257: `pub` because `nestweaver extensions list` documents its filtering
/// as mirroring `query_extensions` "exactly". It had a second, hand-rolled
/// equality-only implementation instead, so the CLI silently answered a
/// different question than the tool. Two implementations of one documented
/// contract is the divergence; sharing this one removes it.
pub fn property_matches(stored: &serde_json::Value, query: &serde_json::Value) -> bool {
    if stored == query {
        return true;
    }
    match (stored, query) {
        // Scalar-in-array membership. A query that is itself an array is NOT
        // treated as a set of alternatives — that would silently turn an exact
        // array comparison into an any-of, which is a different question.
        (serde_json::Value::Array(items), q) if !q.is_array() => items.iter().any(|i| i == q),
        _ => false,
    }
}

/// Return all properties stored for a node, or an empty map.
pub fn get_all_properties(store: &ExtensionStore, uid: &str) -> HashMap<String, serde_json::Value> {
    store.get(uid).cloned().unwrap_or_default()
}

/// Record the current UTC time as `last_indexed_at` for a vault.
///
/// Loads the extension sidecar, sets the property, and writes it back.
/// Best-effort: returns `Ok(timestamp)` on success, or an error on I/O
/// failure. The returned string is RFC 3339-ish UTC (e.g.
/// `2026-05-27T12:34:56Z`).
pub fn record_last_indexed_at(db_path: &Path, vault_uid: &str) -> Result<String, anyhow::Error> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let ts = format_epoch_secs(now.as_secs() as i64);
    let mut store = load_extensions(db_path);
    set_property(
        &mut store,
        vault_uid,
        "last_indexed_at",
        serde_json::Value::String(ts.clone()),
    );
    save_extensions(db_path, &store)?;
    Ok(ts)
}

/// Read the `last_indexed_at` timestamp for a vault from the extension
/// sidecar. Returns `None` when the sidecar is missing or the vault has
/// no recorded timestamp.
pub fn get_last_indexed_at(db_path: &Path, vault_uid: &str) -> Option<String> {
    let store = load_extensions(db_path);
    get_property(&store, vault_uid, "last_indexed_at")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Render Unix epoch seconds as RFC 3339-ish UTC (`YYYY-MM-DDTHH:MM:SSZ`).
/// Mirrors `secs_to_ymd_hms` from `index_md.rs`.
pub(crate) fn format_epoch_secs(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400);
    let hour = (secs_of_day / 3600) as u32;
    let minute = ((secs_of_day % 3600) / 60) as u32;
    let second = (secs_of_day % 60) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y } as i32;
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Canonical sidecar path: `<db>.extensions.json`.
fn sidecar_path(db_path: &Path) -> std::path::PathBuf {
    let mut s = db_path.as_os_str().to_owned();
    s.push(".extensions.json");
    std::path::PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    /// nw-109: with every property in a real sidecar array-valued, exact-only
    /// matching meant key+value mode returned 0 results for 100% of live data —
    /// the obvious question ("which nodes carry alias Widget") had no
    /// expressible form. Membership makes it answerable.

    /// Exercise the real directory fsync failure after rename using a child
    /// with a fault restricted to its disposable extension sidecar parent.
    #[cfg(target_os = "linux")]
    #[test]
    fn extension_parent_sync_failure_discloses_applied_write() {
        const CHILD: &str = "NW_EXTENSION_PARENT_SYNC_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = std::path::PathBuf::from(root);
            let db = root.join("brain.lbug");
            let earlier = br#"{"fixture":{"value":1}}"#;
            let later = br#"{"fixture":{"value":2}}"#;
            write_extensions_serialized(&db, earlier).unwrap();
            assert_eq!(std::fs::read(sidecar_path(&db)).unwrap(), earlier);
            std::fs::write(root.join("fail"), b"fail").unwrap();
            let error = write_extensions_serialized(&db, later).unwrap_err();
            assert!(
                error.to_string().contains("may already have been applied"),
                "{error}"
            );
            assert_eq!(std::fs::read(sidecar_path(&db)).unwrap(), later);
            assert!(
                std::fs::read_to_string(root.join("fault.log"))
                    .unwrap()
                    .contains("directory sync EIO")
            );
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("fixture");
        std::fs::create_dir(&root).unwrap();
        let shim = directory.path().join("sync-fault.so");
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../nestweaver-store/tests/fixtures/wal-sync-fault.c");
        assert!(
            std::process::Command::new("cc")
                .args(["-shared", "-fPIC"])
                .arg(source)
                .args(["-ldl", "-o"])
                .arg(&shim)
                .status()
                .unwrap()
                .success()
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "extensions::tests::extension_parent_sync_failure_discloses_applied_write",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env("LD_PRELOAD", shim)
            .env("NW_FAULT_ACTIVE_WAL", &root)
            .env("NW_FAULT_FLAG", root.join("fail"))
            .env("NW_FAULT_LOG", root.join("fault.log"))
            .env("NW_FAULT_MODE", "directory-sync")
            .env("NW_FAULT_ONCE", "1")
            .output()
            .unwrap();
        eprintln!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[test]
    fn remove_extension_key_drops_one_key_and_keeps_the_rest() {
        // nw-281(b): `set_extension` requires `value`, so not even a null-set
        // was expressible, and the only delete removed ALL of a uid's
        // properties and was reachable solely from daemon reindex paths.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let mut store = ExtensionStore::new();
        set_property(&mut store, "sym:a", "team_owner", serde_json::json!("core"));
        set_property(&mut store, "sym:a", "deprecated", serde_json::json!(true));
        set_property(&mut store, "sym:b", "team_owner", serde_json::json!("web"));
        save_extensions(&db_path, &store).unwrap();

        assert!(remove_extension_key_durable(&db_path, "sym:a", "deprecated").unwrap());

        let after = load_extensions(&db_path);
        assert_eq!(
            after.get("sym:a").and_then(|p| p.get("team_owner")),
            Some(&serde_json::json!("core")),
            "the sibling key on the same uid must survive"
        );
        assert!(
            after
                .get("sym:a")
                .is_none_or(|p| !p.contains_key("deprecated"))
        );
        assert_eq!(
            after.get("sym:b").and_then(|p| p.get("team_owner")),
            Some(&serde_json::json!("web")),
            "an unrelated uid must be untouched"
        );
    }

    #[test]
    fn remove_extension_key_is_a_confirmed_no_op_and_leaves_no_empty_uid() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        assert!(
            !remove_extension_key_durable(&db_path, "sym:a", "k").unwrap(),
            "no sidecar yet is a no-op, not an error"
        );

        let mut store = ExtensionStore::new();
        set_property(&mut store, "sym:a", "only", serde_json::json!(1));
        save_extensions(&db_path, &store).unwrap();

        assert!(!remove_extension_key_durable(&db_path, "sym:a", "absent").unwrap());
        assert!(!remove_extension_key_durable(&db_path, "sym:missing", "only").unwrap());

        assert!(remove_extension_key_durable(&db_path, "sym:a", "only").unwrap());
        assert!(
            !load_extensions(&db_path).contains_key("sym:a"),
            "an empty property map reads as a present uid to query_extensions; \
             removing the last key must remove the entry"
        );
    }

    #[test]
    fn scalar_query_matches_a_member_of_an_array_valued_property() {
        let mut store: ExtensionStore = Default::default();
        store.insert(
            "repo:widget".to_string(),
            [(
                "aliases".to_string(),
                serde_json::json!(["Widget", "widget"]),
            )]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            query_by_property(&store, "aliases", &serde_json::json!("Widget")),
            vec!["repo:widget"]
        );
        assert!(query_by_property(&store, "aliases", &serde_json::json!("nope")).is_empty());
    }

    /// Exact array equality must keep working, and must stay EXACT — an array
    /// query is one value, not a set of alternatives.
    #[test]
    fn array_query_still_compares_whole_array_not_any_of() {
        let mut store: ExtensionStore = Default::default();
        store.insert(
            "a".to_string(),
            [("t".to_string(), serde_json::json!(["x", "y"]))]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            query_by_property(&store, "t", &serde_json::json!(["x", "y"])),
            vec!["a"]
        );
        // A subset array must NOT match: that would silently reinterpret the
        // query as any-of, which is a different question than the caller asked.
        assert!(query_by_property(&store, "t", &serde_json::json!(["x"])).is_empty());
    }

    /// Scalar properties are unaffected.
    #[test]
    fn scalar_property_still_requires_exact_equality() {
        let mut store: ExtensionStore = Default::default();
        store.insert(
            "a".to_string(),
            [("n".to_string(), serde_json::json!(7))]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            query_by_property(&store, "n", &serde_json::json!(7)),
            vec!["a"]
        );
        assert!(query_by_property(&store, "n", &serde_json::json!(8)).is_empty());
    }

    /// nw-119: the boot-time liveness reconcile skips the full-graph walk when
    /// no extension key is a shared-finalizer UID. That skip must be an
    /// EQUIVALENCE, not an approximation — the retain clause keeps every
    /// non-shared key unconditionally, so a scan could not have removed them.
    ///
    /// Guarding the predicate directly: if this ever starts reporting true for
    /// ordinary application keys, the optimisation would begin skipping a scan
    /// that matters.
    #[test]
    fn only_shared_finalizer_uids_can_ever_be_removed_by_a_liveness_scan() {
        // Opaque application metadata — must survive a restart even with no
        // matching graph node, so a liveness scan is irrelevant to it.
        assert!(!is_shared_finalizer_graph_uid("proj:anything"));
        assert!(!is_shared_finalizer_graph_uid("note:vlt:unrelated:abc:def"));
        assert!(!is_shared_finalizer_graph_uid("not-a-uid"));
        assert!(!is_shared_finalizer_graph_uid(""));
    }

    /// The skip is decided purely by the sidecar's own keys, so a database with
    /// only opaque keys never pays for the graph walk that cost 41.6s of a
    /// 53.9s daemon boot on the production graph.
    #[test]
    fn liveness_scan_is_skipped_when_no_key_is_a_shared_finalizer_uid() {
        let mut extensions: ExtensionStore = Default::default();
        extensions.insert("proj:alpha".to_string(), Default::default());
        extensions.insert("note:vlt:other:aaa:bbb".to_string(), Default::default());

        let needs = extensions
            .keys()
            .any(|uid| is_shared_finalizer_graph_uid(uid));
        assert!(
            !needs,
            "a sidecar of purely opaque keys must not trigger a full-graph walk"
        );

        // And every one of them is retained regardless of liveness, which is
        // why skipping the walk cannot change the outcome.
        let live: std::collections::BTreeSet<String> = Default::default();
        let protected: std::collections::BTreeSet<String> = Default::default();
        let before = extensions.len();
        extensions.retain(|uid, _| {
            !is_shared_finalizer_graph_uid(uid) || live.contains(uid) || protected.contains(uid)
        });
        assert_eq!(
            extensions.len(),
            before,
            "no key may be dropped when the scan is skipped"
        );
    }

    fn test_pending_handoff(operation_id: &str, source_uid: &str) -> PendingExtensionHandoff {
        PendingExtensionHandoff {
            operation_id: operation_id.to_string(),
            activation_generation: 17,
            source_uid: source_uid.to_string(),
            predicted_destination_uid: source_uid.replacen("file:old:", "file:new:", 1),
            identity: JournalHandoffIdentity::File {
                destination_repo_uid: "repo:new:aaaaaaaaaaaa".to_string(),
                path: format!("/src/{source_uid}.rs"),
            },
            properties: BTreeMap::from([(
                "owner".to_string(),
                serde_json::json!({"operation": operation_id}),
            )]),
        }
    }

    fn write_test_handoffs(db_path: &Path, mut entries: Vec<PendingExtensionHandoff>) {
        entries.sort_by(|left, right| {
            (&left.operation_id, &left.source_uid).cmp(&(&right.operation_id, &right.source_uid))
        });
        write_extension_handoff_journal(&extension_handoff_journal_path(db_path), entries).unwrap();
    }

    fn handoff_snapshot(db_path: &Path) -> (Vec<u8>, Vec<PendingExtensionHandoff>) {
        let path = extension_handoff_journal_path(db_path);
        let bytes = std::fs::read(&path).unwrap();
        let entries = load_extension_handoff_journal(&path)
            .unwrap()
            .unwrap()
            .entries;
        (bytes, entries)
    }

    #[test]
    fn moved_symbol_extension_handoff_is_consumed_by_real_reindex_and_survives_reopen() {
        use nestweaver_schema::repo_uid;
        use nestweaver_store::GraphStore;

        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join("repo");
        std::fs::create_dir_all(repo_path.join("src")).unwrap();
        let source_path = repo_path.join("src/lib.rs");
        std::fs::write(&source_path, "pub fn handler() -> u32 {\n    1\n}\n").unwrap();
        let db_path = dir.path().join("graph.lbug");
        let repo_url = "https://github.com/example/extension-handoff";

        crate::index::index_directory_with_options(
            &repo_path, &db_path, "old", repo_url, "source", true, None,
        )
        .unwrap();
        let store = GraphStore::open(&db_path).unwrap();
        let source_repo_uid = repo_uid("old", repo_url);
        let source_symbol = store
            .lookup_symbols_by_repo(&source_repo_uid)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.name == "handler")
            .unwrap();
        let canonical_id = source_symbol.canonical_id.clone().unwrap();
        let source_uid = source_symbol.uid.clone();
        let mut extensions = ExtensionStore::new();
        set_property(
            &mut extensions,
            &source_uid,
            "owner",
            serde_json::json!("platform"),
        );
        save_extensions(&db_path, &extensions).unwrap();

        let plan = store.plan_instance_uid_migration("old", "new").unwrap();
        let prepared = prepare_instance_uid_migration_with_finalizers(
            &db_path,
            "old",
            "new",
            &plan,
            &InstanceMigrationFinalizerPlan {
                repo_uids: vec![source_repo_uid.clone()],
                search_reconciliation_required: false,
            },
        )
        .unwrap();
        store.merge_instance_ids("old", "new").unwrap();
        let graph_applied =
            mark_instance_extension_migration_graph_applied(&db_path, &prepared).unwrap();
        crate::index::finalize_code_graph_deletion(
            &store,
            &db_path,
            std::slice::from_ref(&source_repo_uid),
            "test instance merge",
        )
        .unwrap();
        let reconciled =
            mark_instance_extension_migration_reconciled(&db_path, &graph_applied).unwrap();
        finalize_instance_extension_migration(&db_path, &reconciled).unwrap();

        assert!(!load_extensions(&db_path).contains_key(&source_uid));
        assert!(extension_handoff_journal_path(&db_path).exists());
        drop(store);

        std::fs::write(
            &source_path,
            "// the declaration moved after the merge\n\n\npub fn handler() -> u32 {\n    2\n}\n",
        )
        .unwrap();
        crate::index::index_directory_with_options(
            &repo_path,
            &db_path,
            "new",
            repo_url,
            "destination",
            true,
            None,
        )
        .unwrap();

        let reopened = GraphStore::open(&db_path).unwrap();
        let destination_repo_uid = repo_uid("new", repo_url);
        let destination_symbol = reopened
            .lookup_symbols_by_repo(&destination_repo_uid)
            .unwrap()
            .into_iter()
            .find(|symbol| symbol.canonical_id.as_deref() == Some(canonical_id.as_str()))
            .unwrap();
        assert_ne!(destination_symbol.uid, source_uid);
        assert_ne!(
            destination_symbol.uid,
            plan.handoffs[0].predicted_destination_uid
        );
        let reopened_extensions = load_extensions(&db_path);
        assert_eq!(
            get_property(&reopened_extensions, &destination_symbol.uid, "owner"),
            Some(&serde_json::json!("platform"))
        );
        assert_eq!(
            query_by_property(
                &reopened_extensions,
                "owner",
                &serde_json::json!("platform")
            ),
            vec![destination_symbol.uid]
        );
        assert!(!extension_handoff_journal_path(&db_path).exists());
    }

    #[test]
    fn round_trip_save_and_load() {
        let tmp = NamedTempFile::new().unwrap();
        let db_path = tmp.path();

        let mut store = ExtensionStore::new();
        set_property(
            &mut store,
            "sym:r:x:1",
            "team_owner",
            serde_json::json!("platform"),
        );
        set_property(
            &mut store,
            "sym:r:x:1",
            "deprecated",
            serde_json::json!(false),
        );
        set_property(
            &mut store,
            "sym:r:y:2",
            "team_owner",
            serde_json::json!("infra"),
        );

        save_extensions(db_path, &store).unwrap();
        let loaded = load_extensions(db_path);

        assert_eq!(
            get_property(&loaded, "sym:r:x:1", "team_owner"),
            Some(&serde_json::json!("platform"))
        );
        assert_eq!(
            get_property(&loaded, "sym:r:x:1", "deprecated"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            get_property(&loaded, "sym:r:y:2", "team_owner"),
            Some(&serde_json::json!("infra"))
        );
    }

    #[test]
    fn query_by_property_finds_matching_uids() {
        let mut store = ExtensionStore::new();
        set_property(&mut store, "uid-a", "team", serde_json::json!("platform"));
        set_property(&mut store, "uid-b", "team", serde_json::json!("infra"));
        set_property(&mut store, "uid-c", "team", serde_json::json!("platform"));

        let mut hits = query_by_property(&store, "team", &serde_json::json!("platform"));
        hits.sort_unstable();
        assert_eq!(hits, vec!["uid-a", "uid-c"]);
    }

    #[test]
    fn load_returns_empty_when_file_missing() {
        let store = load_extensions(Path::new("/tmp/does_not_exist_nestweaver_test.lbug"));
        assert!(store.is_empty());
    }

    #[test]
    fn get_property_returns_none_for_missing_uid() {
        let store = ExtensionStore::new();
        assert_eq!(get_property(&store, "no-such-uid", "key"), None);
    }

    #[test]
    fn record_and_get_last_indexed_at_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        // Write a dummy file so the sidecar path is deterministic.
        std::fs::write(&db_path, b"").unwrap();

        let vault_uid = "vlt:default:abc123";

        // Before recording, should return None.
        assert!(get_last_indexed_at(&db_path, vault_uid).is_none());

        // Record and verify it comes back.
        let ts = record_last_indexed_at(&db_path, vault_uid).unwrap();
        assert!(!ts.is_empty(), "timestamp should be non-empty");

        let got = get_last_indexed_at(&db_path, vault_uid);
        assert_eq!(
            got,
            Some(ts.clone()),
            "should retrieve the recorded timestamp"
        );

        // A different vault UID should still return None.
        assert!(get_last_indexed_at(&db_path, "vlt:default:other").is_none());

        // Recording again should update the timestamp.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let ts2 = record_last_indexed_at(&db_path, vault_uid).unwrap();
        assert!(
            ts2 >= ts,
            "second recording should produce an equal or later timestamp"
        );
        let got2 = get_last_indexed_at(&db_path, vault_uid);
        assert_eq!(got2, Some(ts2));
    }

    #[test]
    fn last_indexed_at_survives_other_property_writes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        std::fs::write(&db_path, b"").unwrap();

        let vault_uid = "vlt:default:xyz789";

        // Record a timestamp.
        let ts = record_last_indexed_at(&db_path, vault_uid).unwrap();

        // Write an unrelated property via the generic path.
        let mut store = load_extensions(&db_path);
        set_property(
            &mut store,
            "sym:r:x:1",
            "team_owner",
            serde_json::json!("platform"),
        );
        save_extensions(&db_path, &store).unwrap();

        // The vault timestamp should still be present.
        let got = get_last_indexed_at(&db_path, vault_uid);
        assert_eq!(
            got,
            Some(ts),
            "timestamp should survive unrelated property writes"
        );
    }

    #[test]
    fn durable_uid_removal_preserves_unrelated_metadata_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let mut store = ExtensionStore::new();
        set_property(
            &mut store,
            "proj:test:remove",
            "external_refs",
            serde_json::json!(["ticket-1"]),
        );
        set_property(
            &mut store,
            "proj:test:keep",
            "tags",
            serde_json::json!(["keep"]),
        );
        save_extensions(&db_path, &store).unwrap();

        assert!(remove_extension_uid_durable(&db_path, "proj:test:remove").unwrap());
        assert!(!remove_extension_uid_durable(&db_path, "proj:test:remove").unwrap());

        let reopened = load_extensions(&db_path);
        assert!(!reopened.contains_key("proj:test:remove"));
        assert_eq!(
            get_property(&reopened, "proj:test:keep", "tags"),
            Some(&serde_json::json!(["keep"]))
        );
    }

    #[test]
    fn durable_uid_removal_propagates_corrupt_input_without_rewriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let extension_path = sidecar_path(&db_path);
        std::fs::write(&extension_path, b"{not-json").unwrap();

        let error = remove_extension_uid_durable(&db_path, "proj:test:remove").unwrap_err();

        assert!(error.to_string().contains("parse extension sidecar"));
        assert_eq!(std::fs::read(&extension_path).unwrap(), b"{not-json");
    }

    #[test]
    fn instance_migration_keeps_distinct_same_line_symbol_occurrences() {
        let source =
            parse_instance_migration_uid("sym:repo:old:111111111111:222222222222:333333333333:4~1")
                .unwrap();
        let destination =
            parse_instance_migration_uid("sym:repo:new:111111111111:222222222222:333333333333:4~1")
                .unwrap();
        let sibling =
            parse_instance_migration_uid("sym:repo:new:111111111111:222222222222:333333333333:4")
                .unwrap();
        assert!(validate_deterministic_destination(source, destination).is_ok());
        assert!(validate_deterministic_destination(source, sibling).is_err());
    }

    #[test]
    fn instance_migration_is_three_phase_deterministic_and_retryable() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let destination = "proj:new:000000000001";
        let target_loser = "proj:new:111111111111";
        let source_a = "proj:old:aaaaaaaaaaaa";
        let source_z = "proj:old:ffffffffffff";
        let source_project = "proj:old:bbbbbbbbbbbb";
        let destination_project = "proj:new:bbbbbbbbbbbb";
        let unrelated = "note:vlt:other:cccccccccccc";
        let malformed = "repo:old:not:a:canonical:uid";

        let mut store = ExtensionStore::new();
        set_property(
            &mut store,
            destination,
            "owner",
            serde_json::json!("destination-wins"),
        );
        set_property(
            &mut store,
            source_z,
            "owner",
            serde_json::json!("source-loses"),
        );
        set_property(
            &mut store,
            source_z,
            "source-fill",
            serde_json::json!({"from": "z", "nested": [1, {"ok": true}]}),
        );
        set_property(
            &mut store,
            source_a,
            "source-fill",
            serde_json::json!({"from": "a", "nested": [2, {"ok": false}]}),
        );
        set_property(
            &mut store,
            target_loser,
            "fill",
            serde_json::json!({"from": "target-loser"}),
        );
        set_property(
            &mut store,
            source_project,
            "project-only",
            serde_json::json!([{"deep": [1, 2, 3]}]),
        );
        set_property(&mut store, unrelated, "keep", serde_json::json!(true));
        set_property(&mut store, malformed, "keep", serde_json::json!("verbatim"));
        save_extensions(&db_path, &store).unwrap();

        let mappings = vec![
            InstanceUidRemap {
                source_uid: target_loser.to_string(),
                destination_uid: destination.to_string(),
            },
            InstanceUidRemap {
                source_uid: source_z.to_string(),
                destination_uid: destination.to_string(),
            },
            InstanceUidRemap {
                source_uid: source_project.to_string(),
                destination_uid: destination_project.to_string(),
            },
            InstanceUidRemap {
                source_uid: source_a.to_string(),
                destination_uid: destination.to_string(),
            },
        ];
        let migration =
            prepare_instance_extension_migration(&db_path, "old", "new", &mappings).unwrap();

        let staged = load_extensions(&db_path);
        assert!(staged.contains_key(source_a));
        assert!(staged.contains_key(source_z));
        assert_eq!(
            get_property(&staged, destination, "owner"),
            Some(&serde_json::json!("destination-wins"))
        );
        assert_eq!(get_property(&staged, destination, "fill"), None);
        assert_eq!(get_property(&staged, destination, "source-fill"), None);
        assert!(!staged.contains_key(destination_project));
        assert_eq!(
            get_property(&staged, unrelated, "keep"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            get_property(&staged, malformed, "keep"),
            Some(&serde_json::json!("verbatim"))
        );

        let graph_applied =
            mark_instance_extension_migration_graph_applied(&db_path, &migration).unwrap();
        // Simulate a crash after graph mutation: recovery reloads the exact
        // validated graph-applied journal instead of accepting an empty plan.
        let retried = pending_instance_extension_migration(&db_path).unwrap();
        assert_eq!(retried, graph_applied);
        let reconciled = mark_instance_extension_migration_reconciled(&db_path, &retried).unwrap();
        finalize_instance_extension_migration(&db_path, &reconciled).unwrap();

        let finalized = load_extensions(&db_path);
        for source in [target_loser, source_a, source_z, source_project] {
            assert!(!finalized.contains_key(source));
        }
        assert!(finalized.contains_key(destination));
        assert!(finalized.contains_key(destination_project));
        assert_eq!(
            get_property(&finalized, destination, "fill"),
            Some(&serde_json::json!({"from": "target-loser"}))
        );
        assert_eq!(
            get_property(&finalized, destination, "source-fill"),
            Some(&serde_json::json!({"from": "a", "nested": [2, {"ok": false}]}))
        );
        assert_eq!(
            get_property(&finalized, destination_project, "project-only"),
            Some(&serde_json::json!([{"deep": [1, 2, 3]}]))
        );
        assert!(finalized.contains_key(unrelated));
        assert!(finalized.contains_key(malformed));
        assert!(!instance_extension_migration_journal_path(&db_path).exists());
    }

    #[test]
    fn instance_migration_fails_closed_on_corrupt_sidecar() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let extension_path = sidecar_path(&db_path);
        std::fs::write(&extension_path, b"{not-json").unwrap();

        let error = prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            &[InstanceUidRemap {
                source_uid: "repo:old:aaaaaaaaaaaa".to_string(),
                destination_uid: "repo:new:aaaaaaaaaaaa".to_string(),
            }],
        )
        .unwrap_err();

        assert!(error.to_string().contains("parse extension sidecar"));
        assert_eq!(std::fs::read(&extension_path).unwrap(), b"{not-json");
        assert!(!instance_extension_migration_journal_path(&db_path).exists());
    }

    #[test]
    fn instance_migration_missing_extension_sidecar_still_journals_finalizers() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let migration = prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            &[InstanceUidRemap {
                source_uid: "repo:old:aaaaaaaaaaaa".to_string(),
                destination_uid: "repo:new:aaaaaaaaaaaa".to_string(),
            }],
        )
        .unwrap();

        assert!(migration.is_active());
        assert_eq!(
            migration.finalizer_repo_uids(),
            &["repo:old:aaaaaaaaaaaa".to_string()]
        );
        let graph_applied =
            mark_instance_extension_migration_graph_applied(&db_path, &migration).unwrap();
        let reconciled =
            mark_instance_extension_migration_reconciled(&db_path, &graph_applied).unwrap();
        finalize_instance_extension_migration(&db_path, &reconciled).unwrap();
        assert!(!sidecar_path(&db_path).exists());
        assert!(!instance_extension_migration_journal_path(&db_path).exists());
    }

    #[test]
    fn instance_migration_prepare_binds_exact_plan_without_prepublishing() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let source = "repo:old:aaaaaaaaaaaa";
        let destination = "repo:new:aaaaaaaaaaaa";
        let mut store = ExtensionStore::new();
        set_property(&mut store, source, "owner", serde_json::json!("source"));
        save_extensions(&db_path, &store).unwrap();

        let migration = prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            &[InstanceUidRemap {
                source_uid: source.to_string(),
                destination_uid: destination.to_string(),
            }],
        )
        .unwrap();

        assert!(migration.is_active());
        let prepared = load_extensions(&db_path);
        assert!(prepared.contains_key(source));
        assert!(!prepared.contains_key(destination));
        let journal: serde_json::Value = serde_json::from_slice(
            &std::fs::read(instance_extension_migration_journal_path(&db_path)).unwrap(),
        )
        .unwrap();
        assert_eq!(journal["version"], INSTANCE_MIGRATION_VERSION);
        assert_eq!(journal["phase"], "prepared");
        assert_eq!(
            journal["operation_id"].as_str(),
            journal["plan_fingerprint"]
                .as_str()
                .map(|fingerprint| format!("instance-merge:old:new:{fingerprint}"))
                .as_deref()
        );
    }

    #[test]
    fn instance_migration_journal_binds_finalizers_and_requires_reconciled_phase() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let source = "repo:old:aaaaaaaaaaaa";
        let destination = "repo:new:aaaaaaaaaaaa";
        let legacy_scope = "repo:old:legacy-source-scope";
        let mut store = ExtensionStore::new();
        set_property(&mut store, source, "owner", serde_json::json!("source"));
        save_extensions(&db_path, &store).unwrap();

        let migration = prepare_instance_extension_migration_with_finalizers(
            &db_path,
            "old",
            "new",
            &[InstanceUidRemap {
                source_uid: source.to_string(),
                destination_uid: destination.to_string(),
            }],
            &InstanceMigrationFinalizerPlan {
                repo_uids: vec![source.to_string(), legacy_scope.to_string()],
                search_reconciliation_required: true,
            },
        )
        .unwrap();

        assert_eq!(
            migration.finalizer_repo_uids(),
            &[source.to_string(), legacy_scope.to_string()]
        );
        assert!(migration.search_reconciliation_required());
        let journal_path = instance_extension_migration_journal_path(&db_path);
        let journal: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        assert_eq!(journal["version"], INSTANCE_MIGRATION_VERSION);
        assert_eq!(journal["phase"], "prepared");
        assert_eq!(
            journal["finalizers"]["repo_uids"],
            serde_json::json!([source, legacy_scope])
        );
        assert_eq!(
            journal["finalizers"]["search_reconciliation_required"],
            true
        );

        let graph_applied =
            mark_instance_extension_migration_graph_applied(&db_path, &migration).unwrap();
        let error = finalize_instance_extension_migration(&db_path, &graph_applied).unwrap_err();
        assert!(error.to_string().contains("reconciled"));
        let reconciled =
            mark_instance_extension_migration_reconciled(&db_path, &graph_applied).unwrap();
        assert!(reconciled.reconciled());
        finalize_instance_extension_migration(&db_path, &reconciled).unwrap();
        assert!(!journal_path.exists());
    }

    #[test]
    fn existing_instance_migration_journal_requires_the_exact_current_plan() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let first = InstanceUidRemap {
            source_uid: "repo:old:aaaaaaaaaaaa".to_string(),
            destination_uid: "repo:new:aaaaaaaaaaaa".to_string(),
        };
        let extra = InstanceUidRemap {
            source_uid: "proj:old:bbbbbbbbbbbb".to_string(),
            destination_uid: "proj:new:bbbbbbbbbbbb".to_string(),
        };
        let mut store = ExtensionStore::new();
        set_property(
            &mut store,
            &first.source_uid,
            "first",
            serde_json::json!(true),
        );
        set_property(
            &mut store,
            &extra.source_uid,
            "extra",
            serde_json::json!(true),
        );
        save_extensions(&db_path, &store).unwrap();
        prepare_instance_extension_migration(&db_path, "old", "new", std::slice::from_ref(&first))
            .unwrap();

        let extra_error =
            prepare_instance_extension_migration(&db_path, "old", "new", &[first.clone(), extra])
                .unwrap_err();
        assert!(
            extra_error
                .to_string()
                .contains("exact current graph and finalizer plan")
        );

        let missing_error =
            prepare_instance_extension_migration(&db_path, "old", "new", &[]).unwrap_err();
        assert!(
            missing_error
                .to_string()
                .contains("exact current graph and finalizer plan")
        );

        let changed_finalizer_error = prepare_instance_extension_migration_with_finalizers(
            &db_path,
            "old",
            "new",
            std::slice::from_ref(&first),
            &InstanceMigrationFinalizerPlan {
                repo_uids: vec![first.source_uid.clone()],
                search_reconciliation_required: true,
            },
        )
        .unwrap_err();
        assert!(
            changed_finalizer_error
                .to_string()
                .contains("exact current graph and finalizer plan")
        );
    }

    #[test]
    fn instance_migration_journal_rejects_schema_identity_and_semantic_tampering() {
        use nestweaver_store::InstanceUidRemap;

        fn wrong_version(journal: &mut serde_json::Value) {
            journal["version"] = serde_json::json!(99);
        }
        fn wrong_phase(journal: &mut serde_json::Value) {
            journal["phase"] = serde_json::json!("invented");
        }
        fn wrong_fingerprint(journal: &mut serde_json::Value) {
            journal["plan_fingerprint"] = serde_json::json!("00");
        }
        fn wrong_operation(journal: &mut serde_json::Value) {
            journal["operation_id"] = serde_json::json!("instance-merge:other");
        }
        fn wrong_kind(journal: &mut serde_json::Value) {
            journal["mappings"][0]["destination_uid"] = serde_json::json!("proj:new:aaaaaaaaaaaa");
        }
        fn wrong_source_instance(journal: &mut serde_json::Value) {
            journal["mappings"][0]["source_uid"] = serde_json::json!("repo:other:aaaaaaaaaaaa");
        }
        fn wrong_destination_instance(journal: &mut serde_json::Value) {
            journal["mappings"][0]["destination_uid"] =
                serde_json::json!("repo:other:aaaaaaaaaaaa");
        }
        fn wrong_destination_hash(journal: &mut serde_json::Value) {
            journal["mappings"][0]["destination_uid"] = serde_json::json!("repo:new:bbbbbbbbbbbb");
        }
        fn extra_mapping(journal: &mut serde_json::Value) {
            journal["mappings"].as_array_mut().unwrap().insert(
                0,
                serde_json::json!({
                    "source_uid": "proj:old:bbbbbbbbbbbb",
                    "destination_uid": "proj:new:bbbbbbbbbbbb"
                }),
            );
        }
        fn missing_mapping(journal: &mut serde_json::Value) {
            journal["mappings"].as_array_mut().unwrap().clear();
        }
        fn duplicate_mapping(journal: &mut serde_json::Value) {
            let duplicate = journal["mappings"][0].clone();
            journal["mappings"].as_array_mut().unwrap().push(duplicate);
        }
        fn chained_project_mappings(journal: &mut serde_json::Value) {
            journal["mappings"] = serde_json::json!([
                {
                    "source_uid": "proj:new:bbbbbbbbbbbb",
                    "destination_uid": "proj:new:cccccccccccc"
                },
                {
                    "source_uid": "proj:old:aaaaaaaaaaaa",
                    "destination_uid": "proj:new:bbbbbbbbbbbb"
                }
            ]);
        }
        fn mismatched_pair(journal: &mut serde_json::Value) {
            journal["from_id"] = serde_json::json!("other");
        }
        fn wrong_finalizer_instance(journal: &mut serde_json::Value) {
            journal["finalizers"]["repo_uids"][0] = serde_json::json!("repo:other:aaaaaaaaaaaa");
        }
        fn missing_repo_finalizer(journal: &mut serde_json::Value) {
            journal["finalizers"]["repo_uids"] = serde_json::json!([]);
        }
        fn unsorted_repo_finalizers(journal: &mut serde_json::Value) {
            journal["finalizers"]["repo_uids"] =
                serde_json::json!(["repo:old:bbbbbbbbbbbb", "repo:old:aaaaaaaaaaaa"]);
        }
        fn wrong_search_finalizer(journal: &mut serde_json::Value) {
            journal["finalizers"]["search_reconciliation_required"] = serde_json::json!(true);
        }
        fn wrong_extension_requirement(journal: &mut serde_json::Value) {
            journal["extension_metadata_required"] = serde_json::json!(false);
        }
        fn unknown_finalizer_field(journal: &mut serde_json::Value) {
            journal["finalizers"]["invented"] = serde_json::json!(true);
        }

        type JournalTamper = fn(&mut serde_json::Value);
        type TamperCase = (&'static str, JournalTamper);
        let cases: &[TamperCase] = &[
            ("version", wrong_version),
            ("phase", wrong_phase),
            ("fingerprint", wrong_fingerprint),
            ("operation", wrong_operation),
            ("kind", wrong_kind),
            ("source-instance", wrong_source_instance),
            ("destination-instance", wrong_destination_instance),
            ("destination-hash", wrong_destination_hash),
            ("extra", extra_mapping),
            ("missing", missing_mapping),
            ("duplicate", duplicate_mapping),
            ("chain", chained_project_mappings),
            ("pair", mismatched_pair),
            ("finalizer-instance", wrong_finalizer_instance),
            ("finalizer-missing-repo", missing_repo_finalizer),
            ("finalizer-unsorted", unsorted_repo_finalizers),
            ("finalizer-search", wrong_search_finalizer),
            ("extension-required", wrong_extension_requirement),
            ("finalizer-unknown-field", unknown_finalizer_field),
        ];

        for (case, tamper) in cases {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("test.lbug");
            let source = "repo:old:aaaaaaaaaaaa";
            let mut store = ExtensionStore::new();
            set_property(&mut store, source, "owner", serde_json::json!("source"));
            save_extensions(&db_path, &store).unwrap();
            prepare_instance_extension_migration(
                &db_path,
                "old",
                "new",
                &[InstanceUidRemap {
                    source_uid: source.to_string(),
                    destination_uid: "repo:new:aaaaaaaaaaaa".to_string(),
                }],
            )
            .unwrap();
            let journal_path = instance_extension_migration_journal_path(&db_path);
            let mut journal: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
            tamper(&mut journal);
            std::fs::write(&journal_path, serde_json::to_vec_pretty(&journal).unwrap()).unwrap();

            let error = pending_instance_extension_migration(&db_path)
                .unwrap_err()
                .to_string();
            assert!(!error.is_empty(), "tamper case {case} was accepted");
        }
    }

    #[test]
    fn real_journal_atomic_write_persist_failure_is_retryable_without_prepublish() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let source = "repo:old:aaaaaaaaaaaa";
        let destination = "repo:new:aaaaaaaaaaaa";
        let mapping = InstanceUidRemap {
            source_uid: source.to_string(),
            destination_uid: destination.to_string(),
        };
        let mut store = ExtensionStore::new();
        set_property(&mut store, source, "owner", serde_json::json!("source"));
        save_extensions(&db_path, &store).unwrap();

        let error = prepare_instance_extension_migration_with_write(
            &db_path,
            "old",
            "new",
            std::slice::from_ref(&mapping),
            |path, journal| {
                write_instance_extension_migration_journal(path, journal)?;
                anyhow::bail!("injected failure after real atomic journal persist")
            },
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("after real atomic journal persist")
        );
        assert!(instance_extension_migration_journal_path(&db_path).exists());
        let unchanged = load_extensions(&db_path);
        assert!(unchanged.contains_key(source));
        assert!(!unchanged.contains_key(destination));

        let retried = prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            std::slice::from_ref(&mapping),
        )
        .unwrap();
        assert!(retried.is_active());
    }

    #[test]
    fn real_journal_unlink_sync_failure_restores_retry_plan() {
        use nestweaver_store::InstanceUidRemap;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let source = "repo:old:aaaaaaaaaaaa";
        let destination = "repo:new:aaaaaaaaaaaa";
        let mut store = ExtensionStore::new();
        set_property(
            &mut store,
            source,
            "nested",
            serde_json::json!({"retry": [true, {"depth": 4}]}),
        );
        save_extensions(&db_path, &store).unwrap();
        let prepared = prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            &[InstanceUidRemap {
                source_uid: source.to_string(),
                destination_uid: destination.to_string(),
            }],
        )
        .unwrap();
        let graph_applied =
            mark_instance_extension_migration_graph_applied(&db_path, &prepared).unwrap();
        let reconciled =
            mark_instance_extension_migration_reconciled(&db_path, &graph_applied).unwrap();

        let error =
            finalize_instance_extension_migration_with_remove(&db_path, &reconciled, |path| {
                nestweaver_store::durable_sidecar::remove_file_durable_if_exists(path)?;
                Err(std::io::Error::other(
                    "injected parent sync failure after real journal unlink",
                ))
            })
            .unwrap_err();
        assert!(error.to_string().contains("after real journal unlink"));
        assert!(instance_extension_migration_journal_path(&db_path).exists());
        let transformed = load_extensions(&db_path);
        assert!(!transformed.contains_key(source));
        assert_eq!(
            get_property(&transformed, destination, "nested"),
            Some(&serde_json::json!({"retry": [true, {"depth": 4}]}))
        );

        let retried = pending_instance_extension_migration(&db_path).unwrap();
        assert!(retried.reconciled());
        finalize_instance_extension_migration(&db_path, &retried).unwrap();
        assert!(!instance_extension_migration_journal_path(&db_path).exists());
    }

    #[test]
    fn abort_migration_clears_prepared_but_refuses_graph_applied_without_force() {
        // nw-091 / Bug 3B: operator recovery for a wedged migration journal.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let mappings = vec![nestweaver_store::InstanceUidRemap {
            source_uid: "proj:old:bbbbbbbbbbbb".to_string(),
            destination_uid: "proj:new:bbbbbbbbbbbb".to_string(),
        }];
        let journal_path = instance_extension_migration_journal_path(&db_path);

        // No journal → nothing to abort.
        assert_eq!(
            abort_instance_extension_migration(&db_path, false).unwrap(),
            AbortMigrationOutcome::NothingToAbort
        );

        // A Prepared journal (no graph mutation) aborts cleanly.
        prepare_instance_extension_migration(&db_path, "old", "new", &mappings).unwrap();
        assert!(journal_path.exists());
        assert_eq!(
            abort_instance_extension_migration(&db_path, false).unwrap(),
            AbortMigrationOutcome::AbortedPrepared
        );
        assert!(!journal_path.exists());

        // A graph_applied journal is refused without --force (the journal survives).
        let migration =
            prepare_instance_extension_migration(&db_path, "old", "new", &mappings).unwrap();
        mark_instance_extension_migration_graph_applied(&db_path, &migration).unwrap();
        assert!(abort_instance_extension_migration(&db_path, false).is_err());
        assert!(
            journal_path.exists(),
            "a refused abort must not remove the journal"
        );
        // --force discards it (the graph mutation stays; operator reconciles).
        assert_eq!(
            abort_instance_extension_migration(&db_path, true).unwrap(),
            AbortMigrationOutcome::ForceDiscardedApplied
        );
        assert!(!journal_path.exists());
    }

    #[test]
    fn abort_migration_force_discards_unparseable_journal() {
        // A corrupt journal wedges daemon boot but yields no trustworthy
        // phase information — --force must still be able to clear it.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let journal_path = instance_extension_migration_journal_path(&db_path);
        std::fs::write(&journal_path, b"{ not valid json").unwrap();

        // Without --force: refused, journal survives, error points at --force.
        let err = abort_instance_extension_migration(&db_path, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("--force"),
            "error should direct the operator to --force: {err:#}"
        );
        assert!(
            journal_path.exists(),
            "a refused abort must not remove the journal"
        );

        // With --force: discarded so the daemon can boot again. The journal was
        // unreadable, so the outcome must report the phase as unknown —
        // claiming graph-applied would assert something unknowable.
        assert_eq!(
            abort_instance_extension_migration(&db_path, true).unwrap(),
            AbortMigrationOutcome::ForceDiscardedUnknownPhase
        );
        assert!(!journal_path.exists());

        // A structurally-valid-but-semantically-tampered journal (fails
        // validation, not JSON parsing) is equally unrecoverable: same path.
        prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            &[nestweaver_store::InstanceUidRemap {
                source_uid: "proj:old:bbbbbbbbbbbb".to_string(),
                destination_uid: "proj:new:bbbbbbbbbbbb".to_string(),
            }],
        )
        .unwrap();
        let mut journal: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
        journal["version"] = serde_json::json!(999);
        std::fs::write(&journal_path, serde_json::to_vec_pretty(&journal).unwrap()).unwrap();
        assert!(abort_instance_extension_migration(&db_path, false).is_err());
        assert_eq!(
            abort_instance_extension_migration(&db_path, true).unwrap(),
            AbortMigrationOutcome::ForceDiscardedUnknownPhase
        );
        assert!(!journal_path.exists());
    }

    #[test]
    fn prepared_abort_preserves_existing_handoffs_byte_for_byte_and_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let journal_path = instance_extension_migration_journal_path(&db_path);
        write_test_handoffs(
            &db_path,
            vec![test_pending_handoff(
                "operation-a",
                "file:old:aaaaaaaaaaaa:111111111111",
            )],
        );
        let before = handoff_snapshot(&db_path);

        prepare_instance_extension_migration(
            &db_path,
            "old",
            "new",
            &[nestweaver_store::InstanceUidRemap {
                source_uid: "proj:old:bbbbbbbbbbbb".to_string(),
                destination_uid: "proj:new:bbbbbbbbbbbb".to_string(),
            }],
        )
        .unwrap();

        assert_eq!(
            abort_instance_extension_migration(&db_path, false).unwrap(),
            AbortMigrationOutcome::AbortedPrepared
        );
        assert!(!journal_path.exists());
        assert_eq!(handoff_snapshot(&db_path), before);

        assert_eq!(
            abort_instance_extension_migration(&db_path, false).unwrap(),
            AbortMigrationOutcome::NothingToAbort
        );
        assert_eq!(handoff_snapshot(&db_path), before);
    }

    #[test]
    fn forced_applied_and_reconciled_aborts_preserve_all_handoffs_and_on_retry() {
        for reconciled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db_path = dir.path().join("brain.lbug");
            let journal_path = instance_extension_migration_journal_path(&db_path);
            let prepared = prepare_instance_extension_migration(
                &db_path,
                "old",
                "new",
                &[nestweaver_store::InstanceUidRemap {
                    source_uid: "proj:old:bbbbbbbbbbbb".to_string(),
                    destination_uid: "proj:new:bbbbbbbbbbbb".to_string(),
                }],
            )
            .unwrap();
            let operation_b = prepared.journal.as_ref().unwrap().operation_id.clone();
            let graph_applied =
                mark_instance_extension_migration_graph_applied(&db_path, &prepared).unwrap();
            if reconciled {
                mark_instance_extension_migration_reconciled(&db_path, &graph_applied).unwrap();
            }
            write_test_handoffs(
                &db_path,
                vec![
                    test_pending_handoff("operation-a", "file:old:aaaaaaaaaaaa:111111111111"),
                    test_pending_handoff(&operation_b, "file:old:bbbbbbbbbbbb:222222222222"),
                ],
            );
            let before = handoff_snapshot(&db_path);

            assert!(abort_instance_extension_migration(&db_path, false).is_err());
            assert!(journal_path.exists());
            assert_eq!(handoff_snapshot(&db_path), before);

            assert_eq!(
                abort_instance_extension_migration(&db_path, true).unwrap(),
                AbortMigrationOutcome::ForceDiscardedApplied
            );
            assert!(!journal_path.exists());
            assert_eq!(handoff_snapshot(&db_path), before);

            assert_eq!(
                abort_instance_extension_migration(&db_path, true).unwrap(),
                AbortMigrationOutcome::NothingToAbort
            );
            assert_eq!(handoff_snapshot(&db_path), before);
        }
    }
}

#[cfg(test)]
mod write_bound_tests {
    use super::*;

    #[test]
    fn an_oversized_or_control_character_uid_is_refused() {
        let value = serde_json::json!("x");
        assert!(validate_extension_write("sym:a", "team", &value).is_ok());
        let huge = "A".repeat(2_000_000);
        let error = validate_extension_write(&huge, "team", &value).unwrap_err();
        assert!(error.contains("'uid' is 2000000 bytes"), "{error}");
        assert!(error.len() < 200, "the refusal must not echo the uid");
        assert!(validate_extension_write("", "team", &value).is_err());
        assert!(validate_extension_write("sym:\u{1b}[31m", "team", &value).is_err());
    }

    /// A blank uid and one carrying an invisible format/bidi character were
    /// accepted: `char::is_control` covers only `Cc`, and U+202E makes
    /// `sym:abc\u{202E}fed` display as a different uid.
    #[test]
    fn a_blank_or_format_character_uid_is_refused() {
        let value = serde_json::json!("x");
        for uid in [" ", "\t \u{3000}", "\u{2003}"] {
            let error = validate_extension_write(uid, "team", &value).unwrap_err();
            assert!(error.contains("whitespace"), "{uid:?}: {error}");
        }
        for uid in [
            "sym:abc\u{202E}fed",
            "sym:\u{2066}a\u{2069}",
            "sym:a\u{200B}b",
            "sym:\u{FEFF}a",
            "sym:a\u{00AD}b",
            "sym:a\u{E0041}",
            "sym:a\u{061C}",
        ] {
            let error = validate_extension_write(uid, "team", &value).unwrap_err();
            assert!(error.contains("separator or bidi"), "{uid:?}: {error}");
        }
        // Ordinary non-ASCII, inner spaces and joiners in real names pass.
        for uid in [
            "sym:repo:src/caf\u{e9}.rs::f",
            "sym:repo:a b.rs::f",
            "sym:repo:\u{0928}\u{094D}\u{200D}.rs::f",
            "note:\u{1F469}\u{200D}\u{1F4BB}",
        ] {
            assert!(
                validate_extension_write(uid, "team", &value).is_ok(),
                "{uid:?}"
            );
        }
    }

    /// nw-9j7f: blank-rendering fillers, line separators and a leading
    /// combining mark are refused in keys; the fillers and separators in uids.
    #[test]
    fn blank_rendering_and_separator_characters_are_refused_in_keys_and_uids() {
        let value = serde_json::json!("x");
        for key in [
            "\u{3164}",
            "\u{2800}",
            "\u{115F}",
            "\u{17B5}",
            "a\u{2028}b",
            "a\u{2029}b",
            "\u{0301}",
            "\u{0301}e",
        ] {
            let error = validate_extension_write("sym:a", key, &value).unwrap_err();
            assert!(error.contains("'key'"), "{key:?}: {error}");
        }
        for uid in ["sym:a\u{3164}b", "sym:a\u{2028}b", "sym:a\u{2800}b"] {
            let error = validate_extension_uid(uid).unwrap_err();
            assert!(error.contains("'uid'"), "{uid:?}: {error}");
        }
        // Counterweights: joiners, accented keys (precomposed and decomposed,
        // the mark not first) and private-use characters still pass.
        for key in [
            "a\u{200D}b",
            "a\u{200C}b",
            "caf\u{e9}",
            "cafe\u{0301}",
            "\u{E000}icon",
        ] {
            assert!(
                validate_extension_write("sym:a", key, &value).is_ok(),
                "{key:?}"
            );
        }
        // An existing odd key stays removable: unset does not run the
        // set-time key rules.
        let mut store = ExtensionStore::new();
        set_property(&mut store, "sym:a", "\u{3164}", serde_json::json!(1));
        assert!(store.contains_key("sym:a"));
    }

    /// nw-1083: a key follows the uid rules for blank and invisible characters.
    #[test]
    fn a_blank_or_format_character_key_is_refused_on_set_only() {
        let value = serde_json::json!("x");
        for key in ["  ", "\t\u{3000}", "\u{2003}"] {
            let error = validate_extension_write("sym:a", key, &value).unwrap_err();
            assert!(
                error.contains("'key'") && error.contains("whitespace"),
                "{key:?}: {error}"
            );
        }
        for key in [
            "team\u{202E}",
            "\u{200B}",
            "a\u{2066}b",
            "\u{FEFF}k",
            "k\u{00AD}",
        ] {
            let error = validate_extension_write("sym:a", key, &value).unwrap_err();
            assert!(
                error.contains("'key'") && error.contains("separator or bidi"),
                "{key:?}: {error}"
            );
        }
        // Joiners and ordinary non-ASCII keys stay allowed, as for uids.
        for key in ["team_owner", "caf\u{e9} owner", "a\u{200D}b", "a\u{200C}b"] {
            assert!(
                validate_extension_write("sym:a", key, &value).is_ok(),
                "{key:?}"
            );
        }

        // Counterweight: an existing odd key stays removable (unset does not
        // run the set-time key rules).
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.lbug");
        let mut store = ExtensionStore::new();
        set_property(&mut store, "sym:a", "\u{200B}", serde_json::json!(1));
        set_property(&mut store, "sym:a", "keep", serde_json::json!(2));
        save_extensions(&db_path, &store).unwrap();
        assert!(remove_extension_key_durable(&db_path, "sym:a", "\u{200B}").unwrap());
        let after = load_extensions(&db_path);
        assert!(!after["sym:a"].contains_key("\u{200B}"));
        assert!(after["sym:a"].contains_key("keep"));
    }

    /// The sidecar is compact JSON, so the per-value cap (measured compact)
    /// bounds what one value adds to the shared sidecar budget. Pretty output
    /// grew a 60 KB value nested 100 deep to 6.49 MB.
    #[test]
    fn a_deeply_nested_value_costs_the_sidecar_about_its_own_size() {
        let mut value = serde_json::json!("leaf");
        for _ in 0..MAX_EXTENSION_VALUE_DEPTH {
            value = serde_json::json!([value, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
        }
        validate_extension_write("sym:a", "deep", &value).unwrap();
        let value_bytes = serde_json::to_vec(&value).unwrap().len();
        let mut store = ExtensionStore::new();
        set_property_capped(&mut store, "sym:a", "deep", value).unwrap();
        let bytes = serialize_extensions_capped(&store).unwrap();
        assert!(
            bytes.len() < value_bytes + 64,
            "{} sidecar bytes for a {value_bytes}-byte value",
            bytes.len()
        );

        // What is written durably is compact too, and still loads.
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.lbug");
        save_extensions(&db, &store).unwrap();
        let on_disk = std::fs::read(sidecar_path(&db)).unwrap();
        assert_eq!(on_disk.len(), bytes.len());
        assert_eq!(load_extensions_checked(&db).unwrap(), store);

        // A sidecar an older version pretty-printed still reads.
        std::fs::write(
            sidecar_path(&db),
            serde_json::to_vec_pretty(&store).unwrap(),
        )
        .unwrap();
        assert_eq!(load_extensions_checked(&db).unwrap(), store);
    }

    /// A value deeper than the cap is refused before it can make the sidecar
    /// unparseable (`serde_json` stops at 128 levels, and the sidecar adds
    /// two).
    #[test]
    fn an_over_deep_value_is_refused() {
        let mut value = serde_json::json!(1);
        for _ in 0..=MAX_EXTENSION_VALUE_DEPTH {
            value = serde_json::json!([value]);
        }
        let error = validate_extension_write("sym:a", "deep", &value).unwrap_err();
        assert!(error.contains("nests"), "{error}");
        assert_eq!(json_nesting_depth(&serde_json::json!("x")), 0);
        assert_eq!(json_nesting_depth(&serde_json::json!({"a": [1]})), 2);
    }

    #[test]
    fn internal_keys_are_reserved() {
        let error =
            validate_extension_write("vlt:default:x", "last_indexed_at", &serde_json::json!(1))
                .unwrap_err();
        assert!(error.contains("reserved"), "{error}");
        assert!(refuse_reserved_extension_key("last_indexed_at").is_err());
        assert!(refuse_reserved_extension_key("team").is_ok());
    }

    #[test]
    fn node_and_property_caps_refuse_without_changing_the_store() {
        let mut store = ExtensionStore::new();
        for index in 0..MAX_EXTENSION_PROPERTIES_PER_NODE {
            set_property_capped(
                &mut store,
                "sym:a",
                &format!("k{index}"),
                serde_json::json!(1),
            )
            .unwrap();
        }
        let error =
            set_property_capped(&mut store, "sym:a", "one-more", serde_json::json!(1)).unwrap_err();
        assert!(error.contains("maximum"), "{error}");
        assert!(!store["sym:a"].contains_key("one-more"));
        // Overwriting an existing key is always allowed at the cap.
        set_property_capped(&mut store, "sym:a", "k0", serde_json::json!(2)).unwrap();

        let mut store = ExtensionStore::new();
        for index in 0..MAX_EXTENSION_NODES {
            store.insert(format!("n{index}"), HashMap::new());
        }
        assert!(set_property_capped(&mut store, "fresh", "k", serde_json::json!(1)).is_err());
        assert!(!store.contains_key("fresh"));
        assert!(set_property_capped(&mut store, "n0", "k", serde_json::json!(1)).is_ok());
    }

    #[test]
    fn a_sidecar_over_the_byte_cap_is_refused() {
        let mut store = ExtensionStore::new();
        let value = serde_json::json!("v".repeat(MAX_EXTENSION_VALUE_BYTES - 16));
        for index in 0..(MAX_EXTENSION_SIDECAR_BYTES / MAX_EXTENSION_VALUE_BYTES + 1) {
            set_property(&mut store, &format!("n{index}"), "big", value.clone());
        }
        let error = serialize_extensions_capped(&store).unwrap_err();
        assert!(error.contains("maximum"), "{error}");
    }

    #[test]
    fn a_large_value_is_acknowledged_by_size_not_echoed() {
        let small = set_extension_response("sym:a", "team", &serde_json::json!("core"));
        assert_eq!(small["value"], "core");
        let large_value = serde_json::json!("v".repeat(60_000));
        let large = set_extension_response("sym:a", "blob", &large_value);
        assert!(large.get("value").is_none());
        assert_eq!(large["value_echo_omitted"], true);
        assert_eq!(large["value_bytes"], 60_002);
        assert_eq!(large["status"], "saved");
    }

    #[test]
    fn legacy_oversized_entries_are_dropped_or_summarized_for_delivery() {
        let mut properties = HashMap::new();
        properties.insert("team".to_string(), serde_json::json!("core"));
        let mut huge_value = HashMap::new();
        huge_value.insert(
            "blob".to_string(),
            serde_json::json!("v".repeat(MAX_EXTENSION_VALUE_BYTES + 1)),
        );
        let mut entries = vec![
            ("A".repeat(2_000_000), properties.clone()),
            ("sym:a".to_string(), properties),
            ("sym:b".to_string(), huge_value),
        ];
        assert_eq!(bound_extension_entries(&mut entries), 1);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].1["blob"]["value_omitted"], true);
        assert_eq!(entries[0].1["team"], "core");
    }

    #[test]
    fn oversized_entries_expose_digest_handle() {
        // Two legacy entries share their first 64 characters; the digest, not
        // the prefix, tells them apart.
        let shared = "P".repeat(64);
        let first = format!("{shared}{}", "a".repeat(5_000));
        let second = format!("{shared}{}", "b".repeat(5_000));
        let mut store = ExtensionStore::new();
        set_property(&mut store, &first, "team", serde_json::json!("core"));
        set_property(&mut store, &first, "owner", serde_json::json!("x"));
        set_property(&mut store, &second, "team", serde_json::json!("core"));
        set_property(&mut store, "sym:ok", "team", serde_json::json!("core"));
        let payload = query_extensions_payload(
            &store,
            &serde_json::json!({ "key": "team", "value": "core" }),
        )
        .unwrap();
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["oversized_entries_omitted"], 2);
        let handles = payload["oversized_entries"].as_array().expect("handles");
        assert_eq!(handles.len(), 2, "{payload}");
        let digests: std::collections::HashSet<_> = handles
            .iter()
            .map(|handle| handle["uid_digest"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            digests.len(),
            2,
            "same-prefix entries need distinct digests"
        );
        assert!(digests.contains(&crate::hash::blake3_hex(&first)));
        assert!(digests.contains(&crate::hash::blake3_hex(&second)));
        for handle in handles {
            assert_eq!(handle["uid_bytes"], 5_064);
            assert_eq!(handle["uid_prefix"], shared);
            assert!(
                handle["keys"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|key| key == "team")
            );
        }
        let note = payload["note"].as_str().unwrap();
        assert!(
            note.contains("unset_extension") && note.contains("uid_digest"),
            "{note}"
        );
        assert!(
            payload.to_string().len() < 4_096,
            "handles must stay bounded"
        );
        assert!(!payload.to_string().contains(&"a".repeat(200)));
    }

    #[test]
    fn oversized_handle_lists_the_queried_key_even_when_it_sorts_last() {
        let uid = "L".repeat(MAX_EXTENSION_UID_BYTES + 10);
        let mut store = ExtensionStore::new();
        for index in 0..12 {
            set_property(
                &mut store,
                &uid,
                &format!("alpha{index:02}"),
                serde_json::json!(index),
            );
        }
        set_property(&mut store, &uid, "zeta", serde_json::json!("core"));
        let payload = query_extensions_payload(
            &store,
            &serde_json::json!({ "key": "zeta", "value": "core" }),
        )
        .unwrap();
        let handles = payload["oversized_entries"].as_array().expect("handles");
        assert_eq!(handles.len(), 1, "{payload}");
        let keys = handles[0]["keys"].as_array().unwrap();
        assert_eq!(keys[0], "zeta", "{keys:?}");
        assert!(keys.len() <= MAX_OVERSIZED_HANDLE_KEYS, "{keys:?}");
    }

    #[test]
    fn oversized_handles_are_capped_and_prefix_is_char_boundary_safe() {
        let mut store = ExtensionStore::new();
        for index in 0..30 {
            // Multi-byte characters: a byte-sliced prefix would panic.
            let uid = format!("{}{index}", "é".repeat(MAX_EXTENSION_UID_BYTES));
            set_property(&mut store, &uid, "team", serde_json::json!("core"));
        }
        let payload = query_extensions_payload(
            &store,
            &serde_json::json!({ "key": "team", "value": "core" }),
        )
        .unwrap();
        assert_eq!(payload["oversized_entries_omitted"], 30);
        let handles = payload["oversized_entries"].as_array().unwrap();
        assert_eq!(handles.len(), 20);
        assert_eq!(
            handles[0]["uid_prefix"].as_str().unwrap().chars().count(),
            64
        );
    }

    #[test]
    fn unset_response_bounds_oversized_uid() {
        let huge = "U".repeat(100_000);
        let response = unset_extension_response(&huge, "team", true);
        assert!(response.get("uid").is_none(), "{response}");
        assert_eq!(response["uid_bytes"], 100_000);
        assert_eq!(response["uid_digest"], crate::hash::blake3_hex(&huge));
        assert_eq!(response["uid_echo_omitted"], true);
        assert_eq!(response["status"], "removed");
        assert_eq!(response["removed"], true);
        assert!(response.to_string().len() < 1_024);

        let ordinary = unset_extension_response("sym:a", "team", false);
        assert_eq!(ordinary["uid"], "sym:a");
        assert_eq!(ordinary["key"], "team");
        assert_eq!(ordinary["status"], "absent");
        assert_eq!(ordinary["removed"], false);
        assert!(ordinary.get("uid_echo_omitted").is_none());

        let long_key = unset_extension_response("sym:a", &"k".repeat(10_000), true);
        assert!(long_key.get("key").is_none());
        assert_eq!(long_key["key_echo_omitted"], true);
        assert_eq!(long_key["removed"], true);
    }

    #[test]
    fn remove_by_digest_is_collision_and_stale_safe() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let shared = "P".repeat(64);
        let first = format!("{shared}{}", "a".repeat(2_000));
        let second = format!("{shared}{}", "b".repeat(2_000));
        let mut store = ExtensionStore::new();
        set_property(&mut store, &first, "team", serde_json::json!("one"));
        set_property(&mut store, &second, "team", serde_json::json!("two"));
        set_property(&mut store, "sym:ok", "team", serde_json::json!("keep"));
        save_extensions(&db_path, &store).unwrap();
        let unchanged = || load_extensions(&db_path);

        // Forged, prefix-only, uppercase and non-oversized digests delete nothing.
        for bogus in [
            "0".repeat(64),
            uid_digest(&first)[..32].to_string(),
            uid_digest(&first).to_uppercase(),
            uid_digest("sym:ok"),
            "not-a-digest".to_string(),
        ] {
            assert_eq!(
                remove_extension_key_by_uid_digest_durable(&db_path, &bogus, "team").unwrap(),
                UidDigestRemoval::Absent,
                "{bogus}"
            );
            assert_eq!(unchanged().len(), 3);
        }
        // A real digest with a key the entry does not carry deletes nothing.
        assert_eq!(
            remove_extension_key_by_uid_digest_durable(&db_path, &uid_digest(&first), "nope")
                .unwrap(),
            UidDigestRemoval::Absent
        );
        assert_eq!(unchanged().len(), 3);

        assert_eq!(
            remove_extension_key_by_uid_digest_durable(&db_path, &uid_digest(&first), "team")
                .unwrap(),
            UidDigestRemoval::Removed
        );
        let after = unchanged();
        assert!(!after.contains_key(&first));
        assert_eq!(
            after[&second]["team"], "two",
            "the same-prefix sibling survives"
        );
        assert_eq!(after["sym:ok"]["team"], "keep");

        // Stale: the entry is already gone.
        assert_eq!(
            remove_extension_key_by_uid_digest_durable(&db_path, &uid_digest(&first), "team")
                .unwrap(),
            UidDigestRemoval::Absent
        );
        assert_eq!(unchanged().len(), 2);
    }

    #[test]
    fn unset_extension_durable_removes_by_digest_and_reports_absent_when_nothing_matches() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("brain.lbug");
        let long = "Q".repeat(MAX_EXTENSION_UID_BYTES + 1);
        let at_limit = "R".repeat(MAX_EXTENSION_UID_BYTES);
        let mut store = ExtensionStore::new();
        set_property(&mut store, &long, "team", serde_json::json!("one"));
        set_property(&mut store, &at_limit, "team", serde_json::json!("two"));
        save_extensions(&db_path, &store).unwrap();
        let sidecar = sidecar_path(&db_path);

        // A digest of a uid at or under the limit never matches: digest
        // removal is for oversized entries only.
        let before = std::fs::read(&sidecar).unwrap();
        let target = UnsetTarget::from_args(
            &serde_json::json!({ "uid_digest": uid_digest(&at_limit), "key": "team" }),
        )
        .unwrap();
        let response = unset_extension_durable(&db_path, &target, "team").unwrap();
        assert_eq!(response["status"], "absent", "{response}");
        assert_eq!(response["removed"], false);
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);

        // A digest that matches nothing writes nothing.
        let target = UnsetTarget::from_args(
            &serde_json::json!({ "uid_digest": "0".repeat(64), "key": "team" }),
        )
        .unwrap();
        let response = unset_extension_durable(&db_path, &target, "team").unwrap();
        assert_eq!(response["status"], "absent", "{response}");
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);

        // The matching digest removes exactly that entry.
        let target = UnsetTarget::from_args(
            &serde_json::json!({ "uid_digest": uid_digest(&long), "key": "team" }),
        )
        .unwrap();
        let response = unset_extension_durable(&db_path, &target, "team").unwrap();
        assert_eq!(response["status"], "removed", "{response}");
        assert_eq!(response["removed"], true);
        let after = load_extensions(&db_path);
        assert!(!after.contains_key(&long));
        assert_eq!(after[&at_limit]["team"], "two");
    }

    #[test]
    fn unset_target_requires_exactly_one_of_uid_and_digest() {
        let digest = "a".repeat(64);
        assert_eq!(
            UnsetTarget::from_args(&serde_json::json!({"uid": "sym:a", "key": "k"})),
            Ok(UnsetTarget::Uid("sym:a".into()))
        );
        assert_eq!(
            UnsetTarget::from_args(&serde_json::json!({"uid_digest": digest, "key": "k"})),
            Ok(UnsetTarget::UidDigest(digest.clone()))
        );
        for bad in [
            serde_json::json!({"key": "k"}),
            serde_json::json!({"uid": "sym:a", "uid_digest": digest, "key": "k"}),
            serde_json::json!({"uid_digest": "short", "key": "k"}),
            serde_json::json!({"uid_digest": "A".repeat(64), "key": "k"}),
            serde_json::json!({"uid": 3, "key": "k"}),
        ] {
            assert!(UnsetTarget::from_args(&bad).is_err(), "{bad}");
        }
    }
}
