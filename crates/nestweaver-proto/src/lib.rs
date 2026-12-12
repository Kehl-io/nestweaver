pub mod nestweaver_daemon_v1 {
    tonic::include_proto!("nestweaver.daemon.v1");
}

pub use nestweaver_daemon_v1::*;

impl HealthCheckResponse {
    /// Whether the daemon reports that it serves a read-only snapshot
    /// replica (nw-1013). An older daemon never sends the field, and its
    /// absence reads as writable: such a daemon still refuses writes at call
    /// time if it is a replica, so this only decides what is advertised.
    pub fn serves_read_only_replica(&self) -> bool {
        self.read_only.unwrap_or(false)
    }
}

impl WatchVaultResponse {
    /// Stable wire reason shared by watch refusal producers and consumers.
    pub const REFUSAL_DUPLICATE_VAULT_NAME: &str = "duplicate_vault_name";
}

/// Decode note outcomes identically for local MCP and federated clients.
/// Old found-note responses remain readable; old blank responses cannot be
/// mistaken for a successful note when their outcome was lost in transit.
pub fn note_get_json(response: &NoteGetResponse) -> Result<serde_json::Value, String> {
    use serde_json::{Value, json};
    let value = if !response.result_json.is_empty() {
        serde_json::from_str::<Value>(&response.result_json)
            .map_err(|error| format!("invalid daemon note outcome: {error}"))?
    } else {
        let mut value = json!({
            "uid": response.uid, "title": response.title, "path": response.path,
            "note_kind": response.note_kind, "word_count": response.word_count,
            "section_count": response.section_count,
            "frontmatter": serde_json::from_str::<Value>(&response.frontmatter_json)
                .unwrap_or_else(|_| json!({})),
            "outline": response.outline.iter().map(|heading| json!({
                "uid": heading.uid, "level": heading.level, "text": heading.text,
                "slug": heading.slug, "line": heading.line,
            })).collect::<Vec<_>>(),
        });
        if let Some(body) = &response.body {
            value["body"] = json!(body);
        }
        value
    };
    let valid = match value.get("status").and_then(Value::as_str) {
        Some("ambiguous") => {
            value
                .get("candidate_uids")
                .and_then(Value::as_array)
                .is_some_and(|uids| {
                    uids.len() > 1
                        && uids
                            .iter()
                            .all(|uid| uid.as_str().is_some_and(|s| !s.is_empty()))
                })
                && value
                    .get("candidates")
                    .and_then(Value::as_array)
                    .is_some_and(|candidates| candidates.len() > 1)
        }
        Some("not_found") => true,
        None | Some("ok" | "found") => ["uid", "path"].iter().all(|key| {
            value
                .get(key)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        }),
        _ => false,
    };
    if !valid {
        return Err("daemon returned an incomplete note outcome; upgrade/restart the daemon and retry instead of treating it as an empty note".into());
    }
    Ok(value)
}

#[cfg(test)]
mod note_outcome_tests {
    use super::*;
    use prost::Message;
    use serde_json::json;

    #[test]
    fn release_note_outcome_round_trips_without_identity_defaults() {
        for value in [
            json!({"status":"ambiguous", "title":"Same", "candidate_uids":["note:a","note:b"],
                "candidates":[{"uid":"note:a"},{"uid":"note:b"}], "note":"Use a note UID"}),
            json!({"uid":"note:a", "path":"a.md", "body":"body", "extra":{"preserved":true}}),
            json!({"status":"not_found", "title":"missing"}),
        ] {
            let response = NoteGetResponse {
                result_json: value.to_string(),
                ..Default::default()
            };
            let decoded = NoteGetResponse::decode(response.encode_to_vec().as_slice()).unwrap();
            assert_eq!(note_get_json(&decoded).unwrap(), value);
        }
    }

    #[test]
    fn release_legacy_note_wire_requires_real_identity() {
        let mut bytes = Vec::new();
        for (tag, value) in [(1u32, "note:a"), (2, "A"), (3, "a.md")] {
            prost::encoding::encode_varint(u64::from(tag << 3 | 2), &mut bytes);
            prost::encoding::encode_varint(value.len() as u64, &mut bytes);
            bytes.extend_from_slice(value.as_bytes());
        }
        let decoded = NoteGetResponse::decode(bytes.as_slice()).unwrap();
        assert!(decoded.result_json.is_empty());
        assert_eq!(note_get_json(&decoded).unwrap()["uid"], "note:a");
        assert!(note_get_json(&NoteGetResponse::default()).is_err());
    }

    #[test]
    fn release_malformed_note_outcomes_fail_closed() {
        for payload in [
            "{",
            "null",
            "{}",
            r#"{"status":"ambiguous"}"#,
            r#"{"uid":"","path":"a.md"}"#,
        ] {
            let response = NoteGetResponse {
                result_json: payload.into(),
                ..Default::default()
            };
            assert!(note_get_json(&response).is_err(), "{payload}");
        }
    }
}

/// Exclusion counts describe Git-tracked inventory, never an estimate of
/// unvisited descendants. Null means the Git inventory was unavailable.
pub fn exclusion_inventory_json(value: &ExclusionInventory) -> serde_json::Value {
    serde_json::json!({"patterns": value.patterns, "tracked_files": value.tracked_files,
        "observed_paths": value.observed_paths})
}

/// One lossless structured representation for every prune consumer.
pub fn prune_stale_json(response: &PruneStaleResponse) -> serde_json::Value {
    serde_json::json!({
        "removed_repos": response.removed_repos,
        "removed_vaults": response.removed_vaults,
        "skipped_warnings": response.skipped_warnings,
        "committed": response.committed,
        "reconciliation_failures": response.reconciliation_failures.iter().map(|failure| serde_json::json!({
            "stage": failure.stage, "repo_uid": failure.repo_uid, "message": failure.message,
        })).collect::<Vec<_>>(),
    })
}

/// A `[{path, reason}]` array under `key`, or empty. One reader for every
/// path + reason list in the status disclosure (nw-653, nw-585).
fn path_reason_notes(value: &serde_json::Value, key: &str) -> Vec<PendingReconciliationNote> {
    value
        .get(key)
        .and_then(|v| v.as_array())
        .map(|notes| {
            notes
                .iter()
                .map(|note| PendingReconciliationNote {
                    path: note
                        .get("path")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    reason: note
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// nw-705: map `brain_status`'s `manifest_failures` rows onto the typed
/// status RPC. Empty when the payload has none.
pub fn manifest_failures_from_status_json(value: &serde_json::Value) -> Vec<ManifestRepoFailure> {
    value
        .get("manifest_failures")
        .and_then(|v| v.as_array())
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let text = |key: &str| {
                        row.get(key)
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string()
                    };
                    ManifestRepoFailure {
                        repo_uid: text("repo_uid"),
                        repo_url: text("repo_url"),
                        root: text("root"),
                        reason: text("reason"),
                        remedy: text("remedy"),
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Map `brain_status`'s `cross_repo_links` object onto the typed status RPC.
/// `None` when the payload has none (an older producer).
pub fn cross_repo_links_from_status_json(
    value: &serde_json::Value,
) -> Option<CrossRepoLinksStatus> {
    let links = value.get("cross_repo_links")?;
    let text = |key: &str| {
        links
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    Some(CrossRepoLinksStatus {
        pending: links
            .get("pending")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        reason: text("reason"),
        since: text("since"),
        last_error: text("last_error"),
        failures: links.get("failures").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        last_reconciled_at: text("last_reconciled_at"),
    })
}

/// nw-670 review M3: map `brain_status`'s `code_links` object onto the typed
/// status RPC. `None` when the payload has none (an older producer).
pub fn code_links_from_status_json(value: &serde_json::Value) -> Option<CodeLinksStatus> {
    let links = value.get("code_links")?;
    let text = |key: &str| {
        links
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let number = |key: &str| links.get(key).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    Some(CodeLinksStatus {
        pending: links
            .get("pending")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        reason: text("reason"),
        since: text("since"),
        progress: text("progress"),
        last_error: text("last_error"),
        failures: number("failures"),
        rules_version: number("rules_version"),
        current_rules_version: number("current_rules_version"),
        last_reconciled_at: text("last_reconciled_at"),
        notes_changed_since_indexing: links
            .get("notes_changed_since_indexing")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .map(|row| StaleNotesInVault {
                vault: row
                    .get("vault")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                count: row.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            })
            .collect(),
        notes_changed_as_of: text("notes_changed_as_of"),
        unscoped_projects: links
            .get("unscoped_projects")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        unscoped_project_names: links
            .get("unscoped_project_names")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
    })
}

/// Map the JSON `brain_status` sidecar disclosure onto the typed status RPC.
/// A live daemon always returns `Some`, including empty counts.
pub fn skipped_notes_from_status_json(
    value: &serde_json::Value,
) -> (Option<SkippedNotesStatus>, Option<NotesNearSizeLimit>) {
    let skipped = value
        .get("skipped_notes")
        .map(|skipped| SkippedNotesStatus {
            count: skipped.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            paths: skipped
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|paths| {
                    paths
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            truncated: skipped
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            reconciliation_pending: skipped
                .get("reconciliation_pending")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            reconciliation_pending_notes: path_reason_notes(
                skipped,
                "reconciliation_pending_notes",
            ),
            // nw-585.
            frontmatter_unparsed: skipped
                .get("frontmatter_unparsed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32,
            frontmatter_unparsed_notes: path_reason_notes(skipped, "frontmatter_unparsed_notes"),
            invalid_utf8: skipped
                .get("invalid_utf8")
                .and_then(serde_json::Value::as_u64)
                .and_then(|count| u32::try_from(count).ok()),
            invalid_utf8_notes: path_reason_notes(skipped, "invalid_utf8_notes"),
        });
    let near = value
        .get("notes_near_size_limit")
        .map(|near| NotesNearSizeLimit {
            count: near.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
            notes: near
                .get("notes")
                .and_then(|v| v.as_array())
                .map(|notes| {
                    notes
                        .iter()
                        .filter_map(|note| {
                            Some(NearLimitNote {
                                path: note.get("path")?.as_str()?.to_string(),
                                bytes: note.get("bytes")?.as_u64()?,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            truncated: near
                .get("truncated")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        });
    (skipped, near)
}

#[cfg(test)]
mod additive_status_contract_tests {
    use super::*;
    use prost::Message;

    /// Encode a length-delimited (wire type 2) string field.
    fn string_field(tag: u32, value: &str) -> Vec<u8> {
        let mut out = Vec::new();
        prost::encoding::encode_varint(u64::from(tag << 3 | 2), &mut out);
        prost::encoding::encode_varint(value.len() as u64, &mut out);
        out.extend_from_slice(value.as_bytes());
        out
    }

    /// Encode a varint (wire type 0) field.
    fn varint_field(tag: u32, value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        prost::encoding::encode_varint(u64::from(tag << 3), &mut out);
        prost::encoding::encode_varint(value, &mut out);
        out
    }

    /// An `EmbeddingStatus` exactly as a pre-4.2 daemon put it on the wire:
    /// hand-built tags for fields 1-8 only, with nothing from 4.2 present.
    fn pre_4_2_embedding_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend(string_field(1, "ready")); // state
        bytes.extend(string_field(2, "local")); // backend
        bytes.extend(string_field(3, "auto")); // requested_device
        bytes.extend(string_field(4, "cpu")); // selected_device
        bytes.extend(string_field(5, "old-model")); // model_id
        bytes.extend(varint_field(7, 1)); // metal_compiled
        bytes
    }

    /// A3: the additive-compat claim, tested rather than asserted.
    ///
    /// These are hand-built wire bytes carrying ONLY the fields an older
    /// daemon knew about — not a new struct with new fields left at their
    /// defaults, which would prove nothing. Decoding must succeed and leave
    /// every field added in 4.2 at its proto3 default, so an upgraded client
    /// talking to an old daemon reads "no pass running, nothing queued"
    /// instead of erroring or inventing progress.
    #[test]
    fn a_pre_4_2_daemons_bytes_decode_with_the_new_fields_at_their_defaults() {
        let old_embedding = pre_4_2_embedding_bytes();

        let decoded = EmbeddingStatus::decode(old_embedding.as_slice())
            .expect("a pre-4.2 EmbeddingStatus must still decode");
        assert_eq!(decoded.state, "ready");
        assert_eq!(decoded.model_id, "old-model");
        assert!(decoded.metal_compiled);
        assert!(
            !decoded.pass_active,
            "an old daemon must read as 'no pass running', never as a live embed"
        );
        assert_eq!(decoded.pass_processed, 0);
        assert_eq!(decoded.pass_total, 0);
        assert_eq!(decoded.pass_started_at, 0);
        assert_eq!(decoded.pass_scope, "");

        let mut old_status = Vec::new();
        old_status.extend(varint_field(2, 42)); // notes
        old_status.extend(varint_field(10, 1)); // indexing_active
        old_status.extend(varint_field(12, 3)); // queue_depth
        {
            // embedding_status = 13, a nested message.
            let mut nested = Vec::new();
            prost::encoding::encode_varint(u64::from(13u32 << 3 | 2), &mut nested);
            prost::encoding::encode_varint(old_embedding.len() as u64, &mut nested);
            nested.extend_from_slice(&old_embedding);
            old_status.extend(nested);
        }

        let decoded = BrainStatusResponse::decode(old_status.as_slice())
            .expect("a pre-4.2 BrainStatusResponse must still decode");
        assert_eq!(decoded.notes, 42);
        assert!(decoded.indexing_active);
        assert_eq!(decoded.queue_depth, 3, "the old meaning must be preserved");
        assert_eq!(
            decoded.write_queue_depth, 0,
            "an old daemon reports no blocked writers rather than erroring"
        );
        assert_eq!(decoded.write_holder, "");
        assert_eq!(decoded.write_holder_seconds, 0);
        assert!(!decoded.embedding_status.expect("nested status").pass_active);
        assert!(
            decoded.skipped_notes.is_none(),
            "an old daemon must omit skipped-note disclosure rather than invent an empty sidecar"
        );
        assert!(decoded.notes_near_size_limit.is_none());
    }

    /// The other direction: a 4.2 daemon's bytes must remain readable by a
    /// consumer that only knows the old fields. Prost skips unknown fields, so
    /// re-decoding after stripping is not expressible here; what IS testable
    /// is that setting the new fields never perturbs the old ones on the wire.
    #[test]
    fn new_progress_fields_do_not_disturb_the_pre_4_2_field_values() {
        let old_only = EmbeddingStatus {
            state: "ready".to_string(),
            model_id: "m".to_string(),
            ..Default::default()
        };
        let with_progress = EmbeddingStatus {
            pass_active: true,
            pass_processed: 41_230,
            pass_total: 88_131,
            pass_started_at: 1_700_000_000,
            pass_scope: "all".to_string(),
            ..old_only.clone()
        };
        let round_tripped = EmbeddingStatus::decode(with_progress.encode_to_vec().as_slice())
            .expect("decode round trip");
        assert_eq!(round_tripped.state, old_only.state);
        assert_eq!(round_tripped.model_id, old_only.model_id);
        assert_eq!(round_tripped.pass_total, 88_131);

        // Proto3 omits default-valued scalars, so an IDLE 4.2 daemon must put
        // exactly the pre-4.2 byte sequence on the wire — no new tags at all.
        // Compared against the hand-built old-daemon bytes, not against
        // another instance of this same struct: comparing a struct to itself
        // with the new fields set to the values it already holds cannot fail
        // and proves nothing.
        let idle_4_2 = EmbeddingStatus {
            state: "ready".to_string(),
            backend: "local".to_string(),
            requested_device: "auto".to_string(),
            selected_device: "cpu".to_string(),
            model_id: "old-model".to_string(),
            metal_compiled: true,
            ..Default::default()
        };
        assert_eq!(
            idle_4_2.encode_to_vec(),
            pre_4_2_embedding_bytes(),
            "an idle 4.2 daemon must be byte-identical to a pre-4.2 one"
        );

        // And the converse, so the assertion above is known to be falsifiable:
        // a RUNNING pass does add bytes.
        assert_ne!(
            EmbeddingStatus {
                pass_active: true,
                ..idle_4_2.clone()
            }
            .encode_to_vec(),
            pre_4_2_embedding_bytes(),
        );
    }

    /// nw-1013: a daemon from before the `read_only` health field put only
    /// fields 1-13 on the wire. Its reply must decode as not read-only, and a
    /// replica's reply must survive a round trip as read-only.
    #[test]
    fn an_old_daemons_health_reply_decodes_as_not_read_only() {
        let mut old_health = Vec::new();
        old_health.extend(string_field(1, "12.0.0")); // version
        old_health.extend(string_field(2, "abcd1234")); // instance_id
        old_health.extend(varint_field(7, 4242)); // pid
        old_health.extend(varint_field(11, 1)); // backing_file_valid
        old_health.extend(varint_field(13, 7)); // resolver_generation
        let decoded = HealthCheckResponse::decode(old_health.as_slice())
            .expect("an old HealthCheckResponse must still decode");
        assert_eq!(decoded.version, "12.0.0");
        assert_eq!(decoded.pid, 4242);
        assert_eq!(decoded.read_only, None, "an old daemon sends no field");
        assert!(!decoded.serves_read_only_replica());

        let replica = HealthCheckResponse {
            read_only: Some(true),
            ..Default::default()
        };
        let decoded = HealthCheckResponse::decode(replica.encode_to_vec().as_slice())
            .expect("decode round trip");
        assert!(decoded.serves_read_only_replica());
        let writable = HealthCheckResponse {
            read_only: Some(false),
            ..Default::default()
        };
        assert!(
            !HealthCheckResponse::decode(writable.encode_to_vec().as_slice())
                .expect("decode round trip")
                .serves_read_only_replica()
        );
    }

    #[test]
    fn status_and_hybrid_responses_expose_additive_embedding_telemetry() {
        let status = EmbeddingStatus {
            state: "ready".to_string(),
            backend: "local".to_string(),
            requested_device: "metal".to_string(),
            selected_device: "metal".to_string(),
            model_id: "model".to_string(),
            error: String::new(),
            metal_compiled: true,
            fallback_used: false,
            ..Default::default()
        };
        let brain_status = BrainStatusResponse {
            embedding_status: Some(status),
            ..Default::default()
        };
        assert_eq!(
            brain_status.embedding_status.unwrap().selected_device,
            "metal"
        );

        let search = BrainSearchResponse {
            semantic_applied: false,
            degraded_components: Vec::new(),
            ..Default::default()
        };
        assert!(!search.semantic_applied);
        assert!(search.degraded_components.is_empty());

        let context = BrainContextResponse {
            result_json: "{}".to_string(),
            semantic_applied: false,
            degraded_components: vec!["semantic".to_string()],
        };
        assert_eq!(context.degraded_components, ["semantic"]);
    }

    #[test]
    fn effective_config_roundtrip_preserves_all_three_provenance_states() {
        use effective_config::Source;

        let configured = BrainStatusResponse {
            effective_config: Some(EffectiveConfig {
                source: Some(Source::ConfiguredPath("/tmp/instance.toml".to_string())),
            }),
            ..Default::default()
        };
        let configured =
            BrainStatusResponse::decode(configured.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(
            configured.effective_config.unwrap().source,
            Some(Source::ConfiguredPath(path)) if path == "/tmp/instance.toml"
        ));

        let defaults = BrainStatusResponse {
            effective_config: Some(EffectiveConfig {
                source: Some(Source::CompiledDefaults(
                    effective_config::CompiledDefaults {},
                )),
            }),
            ..Default::default()
        };
        let defaults = BrainStatusResponse::decode(defaults.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(
            defaults.effective_config.unwrap().source,
            Some(Source::CompiledDefaults(_))
        ));

        let unknown = BrainStatusResponse::default();
        let unknown = BrainStatusResponse::decode(unknown.encode_to_vec().as_slice()).unwrap();
        assert!(unknown.effective_config.is_none());
    }

    #[test]
    fn skipped_note_disclosure_roundtrips_on_brain_status() {
        let status = BrainStatusResponse {
            skipped_notes: Some(SkippedNotesStatus {
                count: 1,
                paths: vec!["big.md".to_string()],
                truncated: false,
                ..Default::default()
            }),
            notes_near_size_limit: Some(NotesNearSizeLimit {
                count: 1,
                notes: vec![NearLimitNote {
                    path: "near.md".to_string(),
                    bytes: 600_000,
                }],
                truncated: false,
            }),
            ..Default::default()
        };
        let decoded = BrainStatusResponse::decode(status.encode_to_vec().as_slice()).unwrap();
        let skipped = decoded.skipped_notes.expect("skipped_notes");
        assert_eq!(skipped.count, 1);
        assert_eq!(skipped.paths, ["big.md"]);
        let near = decoded
            .notes_near_size_limit
            .expect("notes_near_size_limit");
        assert_eq!(near.notes[0].path, "near.md");
        assert_eq!(near.notes[0].bytes, 600_000);
    }

    /// nw-653: the daemon's typed status must carry the uncapped owed
    /// reconciliation count and the owed notes' reasons, or `brain status`
    /// through the daemon shows them as bare paths (or not at all, once the
    /// skipped list is truncated).
    #[test]
    fn reconciliation_pending_maps_onto_the_typed_status() {
        let value = serde_json::json!({
            "skipped_notes": {
                "count": 1,
                "paths": ["owed.md"],
                "truncated": false,
                "reconciliation_pending": 3,
                "reconciliation_pending_notes": [
                    {"path": "owed.md", "reason": "not yet reconciled"}
                ]
            }
        });
        let (skipped, _) = skipped_notes_from_status_json(&value);
        let skipped = skipped.expect("skipped_notes");
        assert_eq!(skipped.reconciliation_pending, 3);
        assert_eq!(skipped.reconciliation_pending_notes[0].path, "owed.md");
        assert_eq!(
            skipped.reconciliation_pending_notes[0].reason,
            "not yet reconciled"
        );
    }

    /// nw-585: notes indexed without their frontmatter reach the typed
    /// status with their reason, apart from the skipped count.
    #[test]
    fn frontmatter_unparsed_maps_onto_the_typed_status() {
        let value = serde_json::json!({
            "skipped_notes": {
                "count": 0,
                "paths": [],
                "truncated": false,
                "frontmatter_unparsed": 1,
                "frontmatter_unparsed_notes": [
                    {"path": "/v/Broken.md", "reason": "frontmatter could not be parsed"}
                ]
            }
        });
        let (skipped, _) = skipped_notes_from_status_json(&value);
        let skipped = skipped.expect("skipped_notes");
        assert_eq!(skipped.count, 0);
        assert_eq!(skipped.frontmatter_unparsed, 1);
        assert_eq!(skipped.frontmatter_unparsed_notes[0].path, "/v/Broken.md");
        assert_eq!(
            skipped.frontmatter_unparsed_notes[0].reason,
            "frontmatter could not be parsed"
        );
    }

    #[test]
    fn skipped_notes_json_maps_onto_the_typed_status_messages() {
        let value = serde_json::json!({
            "skipped_notes": {
                "count": 2,
                "paths": ["a.md", "b.md"],
                "truncated": true
            },
            "notes_near_size_limit": {
                "count": 1,
                "notes": [{"path": "c.md", "bytes": 12}],
                "truncated": false
            }
        });
        let (skipped, near) = skipped_notes_from_status_json(&value);
        let skipped = skipped.expect("skipped");
        assert_eq!(skipped.count, 2);
        assert_eq!(skipped.paths, ["a.md", "b.md"]);
        assert!(skipped.truncated);
        let near = near.expect("near");
        assert_eq!(near.notes[0].path, "c.md");
        assert_eq!(near.notes[0].bytes, 12);
        let empty = skipped_notes_from_status_json(&serde_json::json!({}));
        assert!(empty.0.is_none() && empty.1.is_none());
    }
}

/// Fail-closed state machine for daemon indexing progress streams.
///
/// gRPC transport success does not imply that indexing succeeded: logical
/// failures are reported in-band as [`Phase::Error`]. Consumers must also
/// reject streams that end without [`Phase::Done`] and malformed streams that
/// continue after a terminal event.
#[derive(Debug, Default)]
pub struct IndexProgressTracker {
    seen_event: bool,
    last_phase: Option<i32>,
    last_message: String,
    terminal: Option<(Phase, String)>,
}

impl IndexProgressTracker {
    /// Record one in-band progress event.
    pub fn observe(&mut self, progress: &IndexProgress) -> Result<(), IndexProgressError> {
        if let Some((terminal, terminal_message)) = &self.terminal {
            return Err(IndexProgressError::AfterTerminal {
                terminal: match terminal {
                    Phase::Done => "Done",
                    Phase::Error => "Error",
                    _ => "unknown terminal phase",
                },
                terminal_message: terminal_message.clone(),
                phase: progress.phase,
                message: progress.message.clone(),
            });
        }

        self.seen_event = true;
        self.last_phase = Some(progress.phase);
        self.last_message.clone_from(&progress.message);

        if let Ok(phase) = Phase::try_from(progress.phase)
            && matches!(phase, Phase::Done | Phase::Error)
        {
            self.terminal = Some((phase, progress.message.clone()));
        }

        Ok(())
    }

    /// Classify end-of-stream. Only a terminal `Done` is successful.
    pub fn finish(self) -> Result<String, IndexProgressError> {
        match self.terminal {
            Some((Phase::Done, message)) => Ok(message),
            Some((Phase::Error, message)) => Err(IndexProgressError::Reported { message }),
            Some((phase, _)) => Err(IndexProgressError::Truncated {
                last_phase: phase as i32,
                last_message: self.last_message,
            }),
            None if !self.seen_event => Err(IndexProgressError::Empty),
            None => Err(IndexProgressError::Truncated {
                last_phase: self.last_phase.unwrap_or(-1),
                last_message: self.last_message,
            }),
        }
    }
}

/// Logical protocol failures detected while consuming an index stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexProgressError {
    Empty,
    Truncated {
        last_phase: i32,
        last_message: String,
    },
    Reported {
        message: String,
    },
    AfterTerminal {
        terminal: &'static str,
        terminal_message: String,
        phase: i32,
        message: String,
    },
}

impl std::fmt::Display for IndexProgressError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(formatter, "index progress stream was empty"),
            Self::Truncated {
                last_phase,
                last_message,
            } => write!(
                formatter,
                "index progress stream ended before completion (last phase {last_phase}: {last_message})"
            ),
            Self::Reported { message } => {
                write!(formatter, "daemon reported an index error: {message}")
            }
            Self::AfterTerminal {
                terminal,
                terminal_message,
                phase,
                message,
            } => write!(
                formatter,
                "index progress event after terminal {terminal} ({terminal_message}); late phase {phase}: {message}"
            ),
        }
    }
}

impl std::error::Error for IndexProgressError {}

/// Consume a daemon index stream to EOF while reporting each non-transport
/// event to the caller. This keeps terminal-state semantics identical for CLI
/// and MCP callers while allowing each frontend to render progress differently.
pub async fn consume_index_progress<S, F>(
    mut stream: S,
    mut on_progress: F,
) -> Result<String, IndexProgressStreamError>
where
    S: tokio_stream::Stream<Item = Result<IndexProgress, tonic::Status>> + Unpin,
    F: FnMut(&IndexProgress),
{
    use tokio_stream::StreamExt;

    let mut tracker = IndexProgressTracker::default();
    while let Some(progress) = stream.next().await {
        let progress = progress.map_err(IndexProgressStreamError::Transport)?;
        tracker
            .observe(&progress)
            .map_err(IndexProgressStreamError::Protocol)?;
        on_progress(&progress);
    }

    tracker.finish().map_err(IndexProgressStreamError::Protocol)
}

#[derive(Debug)]
pub enum IndexProgressStreamError {
    Transport(tonic::Status),
    Protocol(IndexProgressError),
}

impl std::fmt::Display for IndexProgressStreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(status) => {
                write!(
                    formatter,
                    "index progress transport error: {}",
                    status.message()
                )
            }
            Self::Protocol(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for IndexProgressStreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(status) => Some(status),
            Self::Protocol(error) => Some(error),
        }
    }
}

#[cfg(test)]
mod index_progress_tracker_tests {
    use super::*;

    fn progress(phase: Phase, message: &str) -> IndexProgress {
        IndexProgress {
            phase: phase as i32,
            message: message.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn done_is_the_only_successful_terminal_state() {
        let mut tracker = IndexProgressTracker::default();
        tracker
            .observe(&progress(Phase::Discovering, "scanning"))
            .unwrap();
        tracker.observe(&progress(Phase::Done, "complete")).unwrap();

        assert_eq!(tracker.finish().unwrap(), "complete");
    }

    #[test]
    fn error_empty_and_truncated_streams_fail_closed() {
        let error = IndexProgressTracker::default().finish().unwrap_err();
        assert!(matches!(error, IndexProgressError::Empty));

        let mut truncated = IndexProgressTracker::default();
        truncated
            .observe(&progress(Phase::Writing, "not finished"))
            .unwrap();
        assert!(matches!(
            truncated.finish().unwrap_err(),
            IndexProgressError::Truncated { .. }
        ));

        let mut failed = IndexProgressTracker::default();
        failed
            .observe(&progress(Phase::Error, "parser exploded"))
            .unwrap();
        assert!(matches!(
            failed.finish().unwrap_err(),
            IndexProgressError::Reported { message } if message == "parser exploded"
        ));
    }

    /// nw-127: an in-band terminal error must reach the caller as a REPORTED
    /// error naming the cause, not as a truncated stream.
    ///
    /// The daemon's watchdog used to set its cancel flag and say nothing, so the
    /// client saw the stream simply end and rendered "index progress stream
    /// ended before completion" — indistinguishable from a crash, and shown as a
    /// failure for an index that was still running and went on to SUCCEED. The
    /// watchdog now emits a non-terminal warning (naming
    /// NESTWEAVER_INDEX_TIMEOUT_SECS) and lets the run's own terminal event
    /// report whether it aborted before writing or committed anyway; what
    /// remains pinned here is that any terminal `Phase::Error` still surfaces
    /// as an explanation rather than a truncation.
    #[test]
    fn a_timeout_reported_in_band_beats_a_truncated_stream() {
        // A terminal Error event reported in-band.
        let mut reported = IndexProgressTracker::default();
        reported
            .observe(&progress(Phase::Writing, "still writing"))
            .unwrap();
        reported
            .observe(&progress(
                Phase::Error,
                "index exceeded the 1800s timeout and cancellation was requested",
            ))
            .unwrap();
        let err = reported.finish().unwrap_err();
        match err {
            IndexProgressError::Reported { message } => {
                assert!(message.contains("timeout"), "{message}");
            }
            other => panic!("expected a reported error naming the timeout, got {other:?}"),
        }

        // What it did before: the same run, with the terminal event missing.
        let mut silent = IndexProgressTracker::default();
        silent
            .observe(&progress(Phase::Writing, "still writing"))
            .unwrap();
        assert!(
            matches!(
                silent.finish().unwrap_err(),
                IndexProgressError::Truncated { .. }
            ),
            "without the terminal event the caller can only report a truncated stream"
        );
    }

    /// The watchdog's timeout warning is NON-TERMINAL (its phase defaults to
    /// DISCOVERING), so the run's own late Writing/Done events still land and
    /// the caller's outcome derives from the genuine terminal event. This is
    /// the sequence a cancelled-but-committed index produces; back when the
    /// watchdog emitted a terminal `Phase::Error`, the late Writing/Done
    /// events were rejected as AfterTerminal and an index that had in fact
    /// committed was misreported to the CLI as a failure.
    #[test]
    fn a_non_terminal_timeout_warning_lets_the_real_done_report_through() {
        let mut tracker = IndexProgressTracker::default();
        tracker
            .observe(&progress(
                Phase::Discovering,
                "index exceeded the 1800s timeout and cancellation was requested \
                 (raise NESTWEAVER_INDEX_TIMEOUT_SECS)",
            ))
            .unwrap();
        tracker
            .observe(&progress(
                Phase::Writing,
                "Indexed 239745 files, 3122546 symbols",
            ))
            .unwrap();
        tracker
            .observe(&progress(
                Phase::Done,
                "Done — 239745 files, 3122546 symbols, 4725058 edges. Cancellation was \
                 requested but the index had already passed its last cancellation point and \
                 COMMITTED anyway. To discard this run and re-index from scratch, \
                 run: nestweaver index --repo /repos/big --force",
            ))
            .unwrap();

        let message = tracker.finish().unwrap();
        assert!(
            message.contains("COMMITTED"),
            "a committed-after-cancellation run must say so, got: {message}"
        );
        assert!(
            message.contains("nestweaver index --repo /repos/big --force"),
            "the repair must be named, got: {message}"
        );
        assert!(
            message.contains("239745 files"),
            "the real counts must survive, got: {message}"
        );
    }

    #[test]
    fn any_event_after_a_terminal_event_is_rejected() {
        for terminal in [Phase::Done, Phase::Error] {
            let mut tracker = IndexProgressTracker::default();
            tracker.observe(&progress(terminal, "terminal")).unwrap();

            assert!(matches!(
                tracker.observe(&progress(Phase::Writing, "late")),
                Err(IndexProgressError::AfterTerminal { .. })
            ));
        }
    }
}
