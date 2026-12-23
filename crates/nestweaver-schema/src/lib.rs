// nestweaver-schema: core types and data structures

pub mod confidence;
pub mod edges;
pub mod embedding;
pub mod env;
pub mod http_auth;
pub mod limits;
pub mod nodes;
pub mod provenance;
pub mod repo_url;
pub mod responses;
#[cfg(unix)]
pub mod runtime_paths;
#[cfg(unix)]
pub mod scoped_flock;
pub mod uid;
pub mod version;

pub use confidence::{Language, MatchType, confidence_score};
pub use edges::{
    ALL_EDGE_TYPES, ALL_SYMBOL_EDGE_TYPES, CrossRepoLinkType, EdgeEvidence, EdgeType, ResolvedEdge,
};
pub use embedding::{
    EMBEDDING_PIPELINE_SCHEMA_VERSION, EmbeddingBackend, EmbeddingPipelineV2, EmbeddingPoolingMode,
    EmbeddingQuantization, EmbeddingSimilarity, EmbeddingTruncation,
};
pub use limits::{
    DEFAULT_DRAIN_CEILING_SECS, MAX_SOURCE_NAME_CHARS, drain_ceiling_from_env, parse_drain_ceiling,
    source_name_problem, validate_explicit_source_name,
};
pub use nodes::{
    Contract, EntryPointKind, File, FrameworkHint, Heading, MODULE_OWNER_CONTEXT_CAP,
    MODULE_OWNER_NAME, Note, NoteKind, Project, QualifiedSpec, Repo, ResolvedType, Section,
    Service, Symbol, SymbolKind, Tag, TypeInfo, Vault, Visibility, cap_module_owner_labels,
    file_qualifier_rank, go_receiver_type, is_module_owner, is_module_owner_label,
    module_owner_label, omitted_module_owners_phrase, split_file_qualifier, symbol_display_name,
};
pub use repo_url::{normalized_repo_key, repo_name};
pub use uid::{
    PATH_PLACEHOLDER, UidKind, canonical_symbol_id, contract_shape_key, contract_uid, file_uid,
    heading_uid, normalize_http_path, note_uid, note_uid_of_heading, project_uid, repo_uid,
    repo_uid_of_symbol_uid, scope_hash, scoped_contract_uid, section_uid, service_uid, symbol_uid,
    tag_uid, truncated_hash, vault_uid,
};
pub use version::{core_schema_hash, describe_version_skew, effective_schema_hash};

/// Response construction policy, independent of authorization and traversal
/// depth. Unmarked native clients retain the complete CLI response contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolDeliveryProfile {
    #[default]
    FullCli,
    BoundedMcp,
}
impl ToolDeliveryProfile {
    pub const METADATA_KEY: &'static str = "x-nestweaver-delivery";
    pub fn wire_value(self) -> &'static str {
        match self {
            Self::FullCli => "cli-full",
            Self::BoundedMcp => "mcp-bounded",
        }
    }
    pub fn parse_wire(value: &str) -> Option<Self> {
        match value {
            "cli-full" => Some(Self::FullCli),
            "mcp-bounded" => Some(Self::BoundedMcp),
            _ => None,
        }
    }
}
