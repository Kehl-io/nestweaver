//! The `brain` subcommand family dispatcher.
//!
//! Moved verbatim out of `src/main.rs` (nw-348).

use crate::*;

pub(crate) fn require_complete_graph_publication(
    operation: &str,
    publication: &nestweaver_engine::manifest::GraphMutationPublicationOutcome,
) -> anyhow::Result<()> {
    use nestweaver_engine::manifest::GraphMutationPublicationDisposition;

    if publication.disposition != GraphMutationPublicationDisposition::CommittedDegraded {
        return Ok(());
    }
    let warnings = if publication.warnings.is_empty() {
        "unspecified publication stage".to_string()
    } else {
        publication
            .warnings
            .iter()
            .map(|warning| format!("{}: {}", warning.stage, warning.message))
            .collect::<Vec<_>>()
            .join("; ")
    };
    anyhow::bail!(
        "{operation} committed graph changes (generation {} -> {}), but publication reconciliation is degraded: {warnings}. The graph was NOT rolled back; repair the named stage(s) before treating derived artifacts as current",
        publication.generation_before,
        publication.generation_after,
    )
}

/// Retire prior certification before any direct write. Only a record admitted
/// Current under the exact existing vault/source/policy may later be restored
/// after a clean incremental refresh; missing or stale records cannot be minted.
fn invalidate_direct_vault_derivation(
    store: &GraphStore,
    root: &Path,
    instance_id: &str,
    extra: &[String],
    max_note_bytes: u64,
) -> anyhow::Result<Option<nestweaver_engine::markdown_derivation::VaultDerivationRecord>> {
    use nestweaver_engine::markdown_derivation as derivation;
    let db_path = store
        .db_path()
        .context("vault derivation requires a persistent graph")?;
    let identity = store
        .publication_identity()?
        .context("vault derivation requires a publication identity")?;
    let expected = derivation::expectation(&identity, instance_id);
    let mut records = derivation::load_records(db_path, &expected)?.unwrap_or_default();
    let source = derivation::filesystem_source(root)?;
    let uid = nestweaver_schema::vault_uid(instance_id, &source.canonical_root);
    let admitted = if let Some(record) = records.vaults.get(&uid) {
        let coverage = derivation::coverage_identity(
            Path::new(&source.canonical_root),
            extra,
            max_note_bytes,
            record.coverage.scope.clone(),
        )?;
        if record.derivation_version > derivation::DERIVATION_VERSION {
            anyhow::bail!("vault derivation uses a future version; refusing to replace its proof");
        }
        match store.lookup_vault(&uid) {
            Ok(vault) => derivation::admit_vault(
                Some(&records),
                &expected,
                &vault,
                &source,
                &coverage,
                false,
            )
            .ok()
            .map(|()| record.clone()),
            Err(nestweaver_store::StoreError::NotFound) => None,
            Err(error) => return Err(error.into()),
        }
    } else {
        None
    };
    if records.vaults.remove(&uid).is_some() {
        derivation::save_records(db_path, &records, &expected)?;
    }
    Ok(admitted)
}

/// Restore only the caller's admitted pre-write Current record, after a clean
/// incremental publication and search pass. Recheck binding and current policy;
/// never replace a record installed since it was retired.
fn restore_direct_incremental_derivation(
    store: &GraphStore,
    prior: &nestweaver_engine::markdown_derivation::VaultDerivationRecord,
    extra: &[String],
    max_note_bytes: u64,
) -> anyhow::Result<()> {
    use nestweaver_engine::markdown_derivation as derivation;
    let db_path = store
        .db_path()
        .context("vault derivation requires a persistent graph")?;
    let identity = store
        .publication_identity()?
        .context("vault derivation requires a publication identity")?;
    let expected = derivation::expectation(&identity, &prior.data_instance_id);
    let mut records = derivation::load_records(db_path, &expected)?.unwrap_or_default();
    if records.vaults.contains_key(&prior.vault_uid) {
        anyhow::bail!(
            "vault derivation changed during incremental refresh; refusing to replace its proof"
        );
    }
    let vault = store.lookup_vault(&prior.vault_uid)?;
    let source = derivation::filesystem_source(Path::new(&vault.root_path))?;
    let coverage = derivation::coverage_identity(
        Path::new(&source.canonical_root),
        extra,
        max_note_bytes,
        prior.coverage.scope.clone(),
    )?;
    let mut candidate = derivation::DerivationRecords::default();
    candidate
        .vaults
        .insert(prior.vault_uid.clone(), prior.clone());
    if derivation::admit_vault(
        Some(&candidate),
        &expected,
        &vault,
        &source,
        &coverage,
        false,
    )
    .is_ok()
    {
        records
            .vaults
            .insert(prior.vault_uid.clone(), prior.clone());
        derivation::save_records(db_path, &records, &expected)?;
    }
    Ok(())
}

/// `--name` is echoed by every later vault listing, so refuse one the graph
/// cannot hold (control characters, blank, over-long) before anything runs.
/// A usage error, hence EXIT_USAGE.
fn refuse_invalid_source_name(name: Option<&str>) -> Option<i32> {
    let problem = nestweaver_schema::validate_explicit_source_name(name?).err()?;
    eprintln!("Error: invalid --name: {problem}");
    Some(EXIT_USAGE)
}

pub(crate) fn run_brain(
    command: BrainCommands,
    out: &OutputConfig,
    t0: std::time::Instant,
    use_daemon: bool,
) -> anyhow::Result<(i32, Option<String>)> {
    match command {
        BrainCommands::Add {
            path,
            name,
            instance,
            db,
            config,
            ignore,
            json,
        } => {
            if let Some(code) = refuse_invalid_source_name(name.as_deref()) {
                return Ok((code, None));
            }
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            // Create-operation (like `index`): create a missing parent
            // directory for --db up front instead of failing deep inside
            // the store open with a bare OS error.
            ensure_db_parent_dir(&db_path)?;
            // nw-019: --instance flag > config's instance_id > "default".
            let instance_id_owned =
                resolve_instance_id_for_db(instance, config.as_deref(), &db_path)?;
            let instance_id = instance_id_owned.as_str();
            // Only an explicit `--name` renames: without one a registered vault
            // keeps its stored name, so the engine is asked with an empty name
            // and the daemon is told the name was defaulted.
            let name_given = name.is_some();
            let vault_name = name.unwrap_or_else(|| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("vault")
                    .to_string()
            });
            let requested_name = if name_given {
                vault_name.clone()
            } else {
                String::new()
            };

            if !path.exists() {
                eprintln!("Error: path does not exist: {}", path.display());
                return Ok((EXIT_ERROR, None));
            }
            if !path.is_dir() {
                eprintln!("Error: path is not a directory: {}", path.display());
                return Ok((EXIT_ERROR, None));
            }

            // Auto-detect: report what we think the source is.
            let has_obsidian = path.join(".obsidian").is_dir();
            let kind_hint = if has_obsidian {
                "Obsidian vault"
            } else {
                "markdown folder"
            };
            out.status(&format!(
                "Detected {} at {} -> {}",
                kind_hint,
                path.display(),
                db_path.display()
            ));

            let extra_patterns = parse_ignore_flag(&ignore);
            let note_limits = note_limits_from_config(config.as_deref())?;

            if use_daemon {
                let rt = tokio::runtime::Runtime::new()?;
                let mut client = rt.block_on(nestweaver_client::DaemonClient::connect(
                    &db_path,
                    config.as_deref(),
                ))?;
                // Absolute path: the daemon runs with CWD=/ and would otherwise resolve
                // a client-relative vault path against the wrong directory (indexing 0).
                let vault_abs = abs_for_daemon(&path);
                let req = nestweaver_proto::IndexVaultRequest {
                    vault_path: vault_abs.to_string_lossy().to_string(),
                    vault_name: vault_name.clone(),
                    vault_name_defaulted: !name_given,
                    extra_ignore_patterns: extra_patterns.clone(),
                    instance_id: instance_id.to_string(),
                    max_note_bytes: rpc_max_note_bytes(config.as_deref(), note_limits),
                };
                // nw-192: the daemon formats only a COUNT into its terminal
                // message ("...; N eligible file(s) skipped"), while the
                // direct path below prints "  {path} - {reason}" per file.
                // IndexProgress has carried the per-file `skipped_files` all
                // along and `index` already prints them; only this vault path
                // dropped them on the floor. A reporter saw 210 of 1,244 .md
                // files skipped with no way to learn why, because the daemon
                // serves this by default.
                let mut skipped_files: Vec<nestweaver_proto::IndexSkipDetail> = Vec::new();
                // nw-972: the Done event, for `--json` (same capture as `brain refresh`).
                let mut terminal: Option<nestweaver_proto::IndexProgress> = None;
                let done_message = rt.block_on(async {
                    let stream = client.inner_mut().index_vault(req).await?.into_inner();
                    consume_cli_index_progress(stream, |progress| {
                        let phase_name = match progress.phase {
                            0 => "Discovering",
                            1 => "Parsing",
                            2 => "Resolving",
                            3 => "Writing",
                            4 => "PageRank",
                            5 => "Done",
                            6 => "Error",
                            _ => "Unknown",
                        };
                        eprintln!("[{phase_name}] {}", progress.message);
                        // REPLACE, don't extend: the daemon emits the same
                        // full list on more than one phase message, so
                        // accumulating double-counted every skip.
                        if !progress.skipped_files.is_empty() {
                            skipped_files = progress.skipped_files.clone();
                        }
                        if progress.phase == nestweaver_proto::Phase::Done as i32 {
                            terminal = Some(progress.clone());
                        }
                    })
                    .await
                })?;
                if json {
                    // An older daemon may send no skip rows on its Done event;
                    // fall back to the rows seen on any event, and to the
                    // stream's own terminal message.
                    let (message, skipped, unparsed) =
                        add_json_rows_from_daemon(terminal.as_ref(), &skipped_files, &done_message);
                    return finish_vault_refresh(
                        true,
                        false,
                        &effective_vault_name(terminal.as_ref(), &vault_name),
                        false,
                        &message,
                        &skipped,
                        &unparsed,
                        terminal.as_ref().map_or((None, &[]), |done| {
                            (
                                done.utf8_quality_complete,
                                done.invalid_utf8_notes.as_slice(),
                            )
                        }),
                    );
                }
                if let Some(done) = &terminal {
                    report_invalid_utf8(&done.invalid_utf8_notes);
                }
                if !skipped_files.is_empty() {
                    out.status(&format!("Skipped {} file(s):", skipped_files.len()));
                    for file in &skipped_files {
                        out.status(&format!(
                            "  {} — {}: {}",
                            file.path, file.reason_code, file.detail
                        ));
                    }
                }
                return Ok((EXIT_SUCCESS, None));
            }

            // Direct-write fallback (`--no-daemon`). It writes the graph and
            // the Tantivy index; neither checked for a live daemon holding the
            // same database.
            // nw-684 review: acquiring the write lease creates the database
            // file, so refuse over an unloadable `.brainignore` first -- a
            // refused first add must not leave an empty database behind.
            nestweaver_engine::load_brain_ignore(&path, &extra_patterns)?;
            let write_lease = require_exclusive_store_access(&db_path, "add a vault")?;
            {
                let store = GraphStore::open_or_create_with_authority(&db_path, &write_lease)?;
                nestweaver_engine::manifest::prepare_recreated_store_sidecars(
                    &store,
                    &db_path,
                    instance_id,
                )?;
                let _ = invalidate_direct_vault_derivation(
                    &store,
                    &path,
                    instance_id,
                    &extra_patterns,
                    note_limits.max_note_bytes(),
                )?;
            }
            let full_refresh = index_markdown_directory_with_ignore_and_deletion_count_and_write_lease_and_note_limits(
                &path,
                &db_path,
                instance_id,
                &requested_name,
                &extra_patterns,
                note_limits,
                &write_lease,
            )
            .context("index_markdown_directory")?;
            require_complete_graph_publication("add a vault", &full_refresh.publication)?;
            let result = &full_refresh.index;

            // Record the indexer run timestamp for this vault.
            if let Err(e) = record_last_indexed_at(&db_path, &result.vault_uid) {
                tracing::warn!("failed to record last_indexed_at: {e}");
            }

            let notes_count = result.notes_count;

            if json {
                // Stdout carries only the JSON document; the human sentences
                // are in its `message`.
            } else if result.notes_count == 0 {
                // The Vault node was created, but no markdown files were
                // found. Tell the user clearly rather than print a row of
                // zeros that looks like an indexing bug.
                println!(
                    "No markdown files found in {}. Vault '{}' was registered \
                     so the watcher can pick up notes added later.",
                    path.display(),
                    result.vault_name,
                );
            } else {
                println!(
                    "Indexed vault '{}': {} note(s), {} heading(s), {} section(s), \
                     {} tag(s), {} wikilink edge(s), {} unresolved link \
                     occurrence(s) across {} distinct target(s).",
                    result.vault_name,
                    result.notes_count,
                    result.headings_count,
                    result.sections_count,
                    result.tags_count,
                    result.resolved_link_edges,
                    result.unresolved_link_occurrences,
                    result.unresolved_link_targets,
                );
            }

            // Link notes to code (nw-675: the same reconciliation the
            // daemon route relies on, so the two routes cannot drift).
            reconcile_code_links_direct(
                &db_path,
                &write_lease,
                config.as_deref(),
                &format!("index of vault {}", path.display()),
            );

            // Auto-populate Tantivy BM25 index after brain add so that
            // `brain search` works immediately without a manual reindex.
            let tantivy_path = tantivy_sidecar_path_for(&db_path);
            match TantivyIndex::open_or_create(&tantivy_path) {
                Ok(tantivy) => {
                    let store_for_tantivy =
                        GraphStore::open_read_only_with_authority(&db_path, &write_lease)?;
                    match tantivy.reindex_from_store(&store_for_tantivy) {
                        Ok(count) => {
                            nestweaver_engine::markdown_derivation::stamp_full_refresh_with_store(
                                &store_for_tantivy,
                                &full_refresh,
                                instance_id,
                                &extra_patterns,
                                note_limits.max_note_bytes(),
                            )?;
                            out.status(&format!("Tantivy: indexed {count} document(s)"));
                        }
                        Err(e) => tracing::warn!("Tantivy reindex failed: {e}"),
                    }
                }
                Err(e) => tracing::warn!("Tantivy open failed: {e}"),
            }

            if !result.skipped.is_empty() {
                out.status(&format!("Skipped {} file(s):", result.skipped.len()));
                for sf in &result.skipped {
                    out.status(&format!("  {} - {}", sf.path, sf.reason));
                }
            }
            // nw-585: indexed, but without their frontmatter. The daemon
            // route prints the same lines inside its terminal message.
            if let Some(unparsed) = nestweaver_engine::index_md::frontmatter_unparsed_summary(
                &result.frontmatter_unparsed,
            ) {
                out.status(&unparsed);
            }

            if !json {
                report_invalid_utf8(&full_refresh.invalid_utf8_notes);
            }
            let stats = format!("{} notes in {}", notes_count, format_elapsed(t0.elapsed()));
            if json {
                let (code, _) = finish_vault_refresh(
                    true,
                    false,
                    &result.vault_name,
                    false,
                    &nestweaver_engine::index_md::format_markdown_refresh_summary(&full_refresh),
                    &result
                        .skipped
                        .iter()
                        .map(RefreshSkipRow::from_engine)
                        .collect::<Vec<_>>(),
                    &result
                        .frontmatter_unparsed
                        .iter()
                        .map(RefreshSkipRow::from_engine)
                        .collect::<Vec<_>>(),
                    (
                        Some(full_refresh.utf8_quality_complete),
                        &full_refresh.invalid_utf8_notes,
                    ),
                )?;
                if code != EXIT_SUCCESS {
                    return Ok((code, Some(stats)));
                }
            }
            Ok((EXIT_SUCCESS, Some(stats)))
        }

        BrainCommands::List {
            json,
            upstreams,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            if upstreams {
                let value = collect_vault_sources(&db_path, config.as_deref())?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    print_vault_sources(&value);
                }
                return Ok((vault_sources_exit_code(&value), None));
            }
            // `_checked`: this caller passes an explicit `--config`, which the
            // unchecked wrapper debug-asserts against (a debug build panicked
            // on `brain list --config` whenever a daemon served it).
            let value = if let Some(value) = try_hybrid_json_rpc_checked(
                use_daemon,
                &db_path,
                config.as_deref(),
                "list_vaults",
                serde_json::json!({"include_counts": true}),
            )? {
                value
            } else {
                let store = open_store(Some(&db_path))?;
                nestweaver_engine::index_md::vault_inventory(&store, &db_path)?
            };
            let rows = value
                .as_array()
                .or_else(|| value.get("results").and_then(serde_json::Value::as_array))
                .context("invalid vault inventory response")?;
            if json {
                println!("{}", serde_json::to_string_pretty(rows)?);
            } else if rows.is_empty() {
                println!("No vaults indexed. Try: nestweaver brain add <path>");
            } else {
                for row in rows {
                    println!(
                        "{}\n  UID:   {}\n  Path:  {}\n  Notes: {}\n  Last indexed: {}",
                        row["name"].as_str().unwrap_or("(unknown)"),
                        row["uid"].as_str().unwrap_or("(unknown)"),
                        row["root_path"].as_str().unwrap_or("(unknown)"),
                        row["notes"]
                            .as_u64()
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| "unavailable".into()),
                        vault_last_indexed_text(row)
                    );
                    if let Some(error) = row["inventory_error"].as_str() {
                        println!("  Warning: {error}");
                    }
                }
            }
            // nw-587: a vault this database was asked to hold that the graph
            // no longer has (a WAL move-aside drops whatever the log held) is
            // NAMED, with the command that restores it. stderr in both modes,
            // so the `--json` array keeps its shape. Same engine check
            // `brain status` forwards as a `vault_registration_missing` warning.
            let live = rows
                .iter()
                .filter_map(|row| Some((row["uid"].as_str()?, row["root_path"].as_str()?)));
            match nestweaver_engine::vault_registration::missing(&db_path, live) {
                Ok(missing) => {
                    for entry in &missing {
                        eprintln!(
                            "Warning: {}\n  Run: {}",
                            nestweaver_engine::vault_registration::missing_warning(entry),
                            nestweaver_engine::vault_registration::readd_command(&db_path, entry),
                        );
                    }
                }
                Err(error) => eprintln!(
                    "Warning: cannot tell whether any registered vault is missing from the graph: {error:#}"
                ),
            }
            let unavailable = rows.iter().any(|r| r["notes"].is_null());
            Ok((
                if unavailable {
                    EXIT_ERROR
                } else {
                    EXIT_SUCCESS
                },
                None,
            ))
        }

        BrainCommands::Status { json, db, config } => {
            let db_resolved = resolve_db_with_config(db, config.as_deref())?;
            let db_path = db_resolved.as_path();

            // ── daemon guard ──────────────────────────────────────
            if let Some(value) = try_hybrid_json_rpc_checked(
                use_daemon,
                db_path,
                config.as_deref(),
                "brain_status",
                serde_json::json!({}),
            )? {
                let mut value = value;
                let start_dir = std::env::current_dir()?;
                // nw-7b1h: the daemon has already answered. A persisted config
                // that no longer validates only matters for a future cold
                // start, so it must not fail this read. An explicit --config
                // is still the caller's intent and stays strict. The warning
                // joins the daemon's own `warnings` array in both modes, so
                // every daemon warning is kept.
                let effective = match nestweaver_client::RestartConfig::for_automatic_cold_start(
                    db_path,
                    config.as_deref(),
                ) {
                    Ok(effective) => Some(effective),
                    Err(error) if config.is_none() => {
                        push_status_warning(&mut value, persisted_config_unusable_warning(&error));
                        None
                    }
                    Err(error) => return Err(error),
                };
                let upstream_configs = match &effective {
                    Some(effective) => {
                        nestweaver_client::discovery::discover_upstreams_with_config(
                            &start_dir,
                            effective.as_path(),
                        )
                    }
                    None => Vec::new(),
                };
                let vault_sources = if upstream_configs.is_empty() {
                    None
                } else {
                    Some(collect_vault_sources(db_path, config.as_deref())?)
                };
                if json {
                    if !upstream_configs.is_empty() {
                        // Retain the established metadata key without exposing
                        // credential-bearing endpoint URLs.
                        value["upstreams"] = serde_json::json!(upstream_configs.iter().map(|peer| serde_json::json!({"name":peer.name.as_deref().unwrap_or("upstream"), "mode":peer.mode})).collect::<Vec<_>>());
                    }
                    if let Some(inventory) = &vault_sources {
                        value["vault_sources"] = inventory.clone();
                    }
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    println!("Brain status:");
                    if let Some(observation) = value
                        .get("status_observation")
                        .filter(|observation| observation.is_object())
                    {
                        println!(
                            "  Counts: last observed {} ms ago (generation {}; {}{})",
                            observation["age_ms"],
                            observation["as_of_generation"],
                            if observation["stale"].as_bool() == Some(true) {
                                "stale"
                            } else {
                                "completed observation"
                            },
                            if observation["busy"].as_bool() == Some(true) {
                                "; indexing in progress"
                            } else {
                                ""
                            },
                        );
                    }

                    if let Some(compatibility) = value
                        .get("index_compatibility")
                        .or_else(|| value.pointer("/_meta/index_compatibility"))
                    {
                        print_index_compatibility(
                            compatibility,
                            value
                                .get("status_observation")
                                .filter(|observation| observation.is_object()),
                        );
                    }
                    println!("  Database:  {}", db_path.display());
                    let vault_count = value
                        .get("vault_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    println!("  Vaults:    {}", vault_count);
                    if let Some(vaults) = value.get("vaults").and_then(|v| v.as_array()) {
                        // When two rows share a name we annotate with the
                        // instance_id so the user can target precise removes.
                        // Empty-named rows (phantom registrations) always
                        // get annotated so they don't render as blank lines.
                        let mut name_counts: std::collections::HashMap<&str, usize> =
                            std::collections::HashMap::new();
                        for v in vaults {
                            let name = v["name"].as_str().unwrap_or("?");
                            *name_counts.entry(name).or_insert(0) += 1;
                        }
                        for v in vaults {
                            let name = v["name"].as_str().unwrap_or("?");
                            // nw-269: the MCP route nulls this when a
                            // per-vault `list_notes` fails; `unwrap_or(0)`
                            // printed that as "0 notes".
                            let note_count = render_optional_count(v.get("note_count"));
                            let last_indexed = vault_last_indexed_text(v);
                            let ambiguous = name_counts.get(name).copied().unwrap_or(0) > 1;
                            let unnamed = name.is_empty();
                            if ambiguous || unnamed {
                                let instance = v["instance_id"].as_str().unwrap_or("?");
                                let root_path = v["root_path"].as_str().unwrap_or("?");
                                let display = if unnamed {
                                    format!("<unnamed: {root_path}>")
                                } else {
                                    name.to_string()
                                };
                                println!(
                                    "    - {display} [instance: {instance}] ({note_count} notes, last indexed: {last_indexed})"
                                );
                            } else {
                                println!(
                                    "    - {name} ({note_count} notes, last indexed: {last_indexed})"
                                );
                            }
                            // nw-366. Only on a POSITIVE count. `null` means
                            // the note scan came back short, and a deficit
                            // derived from a partial read is not a deficit —
                            // that is `note_count`'s own rule one line above.
                            if let Some(deficit) = v
                                .get("notes_predating_frontmatter_indexing")
                                .and_then(|value| value.as_u64())
                                .filter(|count| *count > 0)
                            {
                                println!(
                                    "{}",
                                    frontmatter_backfill_warning(
                                        v["root_path"].as_str().unwrap_or("<this vault>"),
                                        deficit,
                                    )
                                );
                            }
                        }
                    }
                    // nw-249(a): `unwrap_or(0)` collapsed a DELIBERATE null.
                    //
                    // The emitter sets these to `null` when the count could
                    // not be READ, and `brain_status`'s own description says:
                    // "a count of `null` means it could NOT BE READ, which is
                    // NOT zero and is not a reason to re-index. Check
                    // `unavailable` (and `counts_complete`) before acting on
                    // any count." This render did exactly what that sentence
                    // forbids — printed `Notes: 0`, which reads as "empty, go
                    // re-index", for a vault that is merely unreadable.
                    //
                    // The MCP client can inspect the null itself; a human
                    // reading the text render cannot. So this surface is the
                    // one that most needs the disclosure, not the least.
                    let count = |key: &str| -> String { render_optional_count(value.get(key)) };
                    println!("  Notes:     {}", count("notes"));
                    println!("  Headings:  {}", count("headings"));
                    println!("  Sections:  {}", count("sections"));
                    println!("  Tags:      {}", count("tags"));
                    println!("  Wikilinks: {}", count("wikilinks"));
                    println!("  Repos:     {}", count("repo_count"));
                    if let Some(skipped) = value.get("skipped_notes") {
                        let skipped_count =
                            skipped.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                        if skipped_count > 0 {
                            println!("  Skipped notes: {skipped_count}");
                            for line in skipped_note_lines(skipped, value.get("vaults")) {
                                println!("    - {line}");
                            }
                            if skipped
                                .get("truncated")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            {
                                println!("    (list truncated)");
                            }
                        }
                        // nw-653: see the typed render above.
                        let pending = skipped
                            .get("reconciliation_pending")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if pending > 0 {
                            println!("  Watcher reconciliation pending: {pending} file(s)");
                            for note in skipped
                                .get("reconciliation_pending_notes")
                                .and_then(|v| v.as_array())
                                .into_iter()
                                .flatten()
                            {
                                let field = |key: &str| {
                                    note.get(key).and_then(|v| v.as_str()).unwrap_or_default()
                                };
                                println!("    - {}: {}", field("path"), field("reason"));
                            }
                        }
                        // nw-585: see the typed render above.
                        let unparsed = skipped
                            .get("frontmatter_unparsed")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if unparsed > 0 {
                            println!(
                                "  Notes indexed without frontmatter (unparsable YAML): {unparsed}"
                            );
                            for note in skipped
                                .get("frontmatter_unparsed_notes")
                                .and_then(|v| v.as_array())
                                .into_iter()
                                .flatten()
                            {
                                let field = |key: &str| {
                                    note.get(key).and_then(|v| v.as_str()).unwrap_or_default()
                                };
                                println!("    - {}: {}", field("path"), field("reason"));
                            }
                        }
                    }
                    // nw-670 review M3: the same line as the typed render.
                    if let Some(line) = nestweaver_proto::code_links_from_status_json(&value)
                        .as_ref()
                        .and_then(format_code_links_status)
                    {
                        println!("  {line}");
                    }
                    if let Some(line) = nestweaver_proto::cross_repo_links_from_status_json(&value)
                        .as_ref()
                        .and_then(format_cross_repo_links_status)
                    {
                        println!("  {line}");
                    }
                    for line in format_manifest_failures_status(
                        &nestweaver_proto::manifest_failures_from_status_json(&value),
                    ) {
                        println!("  {line}");
                    }
                    for line in vault_derivation_status_lines(&value) {
                        println!("  {line}");
                    }
                    for line in daemon_runtime_status_lines(&value) {
                        println!("  {line}");
                    }
                    if let Some(near) = value.get("notes_near_size_limit") {
                        let near_count = near.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                        if near_count > 0 {
                            println!("  Notes approaching size limit: {near_count}");
                            if let Some(notes) = near.get("notes").and_then(|v| v.as_array()) {
                                for note in notes {
                                    let path =
                                        note.get("path").and_then(|v| v.as_str()).unwrap_or("?");
                                    let bytes =
                                        note.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                                    println!("    - {path} ({bytes} bytes)");
                                }
                            }
                            if near
                                .get("truncated")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            {
                                println!("    (list truncated)");
                            }
                        }
                    }
                    // And name what failed, so the reader is not left to infer
                    // it from which rows say "unavailable".
                    if let Some(unavailable) = value.get("unavailable").and_then(|v| v.as_array())
                        && !unavailable.is_empty()
                    {
                        let names: Vec<String> = unavailable
                            .iter()
                            .filter_map(|entry| entry.as_str().map(ToOwned::to_owned))
                            .collect();
                        println!(
                            "  NOTE: {} count(s) could not be read ({}). These are NOT zero, \
                             and re-indexing is not the remedy.",
                            names.len(),
                            names.join(", ")
                        );
                    }
                    if let Some(publication) = value.get("index_publication") {
                        let dirty = publication["dirty"].as_bool().unwrap_or(false);
                        let wedged = publication["wedged"].as_bool().unwrap_or(false);
                        let owner_inactive = value["warnings"].as_array().is_some_and(|warnings| {
                            warnings.iter().any(|warning| {
                                warning["kind"].as_str() == Some("index_publication_owner_inactive")
                            })
                        });
                        if let Some(line) =
                            format_index_publication_line(dirty, wedged, owner_inactive)
                        {
                            println!("{line}");
                        }
                    }
                    if let Some(owner) = value.get("index_publication_owner")
                        && let (Some(token), Some(age)) =
                            (owner["token"].as_u64(), owner["age_secs"].as_u64())
                    {
                        let operation = owner["operation"].as_str().unwrap_or("unknown");
                        println!(
                            "  Publication owner: {} (token {token}, held {age}s)",
                            terminal_safe(operation)
                        );
                    }
                    if let Some(embedding) = value.get("embedding_status") {
                        println!("Embedding:");
                        println!(
                            "{}",
                            format_embedding_status(&embedding_status_from_json(embedding))
                        );
                    }
                    if let Some(search) =
                        value.get("search_status").filter(|value| !value.is_null())
                    {
                        println!("Search index:");
                        println!("{}", format_search_status(&search_status_from_json(search)));
                    }
                    // Interaction tracking — local check (not in MCP response).
                    // The sidecar is created (empty) by `InteractionTracker::new`
                    // when an MCP/daemon starts with --track-interactions, so:
                    //   - file present + scores > 0  -> "enabled, N scored"
                    //   - file present + scores == 0 -> "enabled (no events yet)"
                    //   - file absent                -> "disabled"
                    match nestweaver_engine::load_interaction_data(db_path) {
                        Some(data) if !data.scores.is_empty() => {
                            println!(
                                "  interaction_tracking: enabled ({} nodes scored)",
                                data.scores.len()
                            );
                        }
                        Some(_) => {
                            println!("  interaction_tracking: enabled (no events recorded yet)");
                        }
                        None => {
                            println!(
                                "  interaction_tracking: disabled (run with --track-interactions to enable)"
                            );
                        }
                    }
                    // Forward structured warnings from the MCP response —
                    // duplicate-vault-root collisions, a wedged index
                    // publication, and any kind this binary predates —
                    // through the shared renderer so nothing is dropped.
                    if let Some(warnings) = value.get("warnings").and_then(|v| v.as_array()) {
                        eprint!("{}", format_brain_status_warnings(warnings));
                    }
                    if let Some(inventory) = &vault_sources {
                        println!();
                        print_vault_sources(inventory);
                    }
                }
                return Ok((EXIT_SUCCESS, None));
            }

            let store = open_store(Some(db_path))?;
            let vaults = store.list_vaults(None).map_err(|e| anyhow::anyhow!(e))?;
            let note_count = store.count_notes().map_err(|e| anyhow::anyhow!(e))?;
            let heading_count = store.count_headings().map_err(|e| anyhow::anyhow!(e))?;
            let section_count = store.count_sections().map_err(|e| anyhow::anyhow!(e))?;
            let tag_count = store.count_tags().map_err(|e| anyhow::anyhow!(e))?;
            let wikilink_count = store
                .count_wikilink_edges()
                .map_err(|e| anyhow::anyhow!(e))?;
            let repos = store.list_repos(None).map_err(|e| anyhow::anyhow!(e))?;

            if json {
                // ONE builder, ONE schema: the direct path serves the same
                // top-level document the daemon serves, with the fields only
                // a live daemon can answer honestly emitted as explicit nulls
                // and the bypass disclosed in-band (`degraded_components` +
                // a `daemon_bypassed` warning + a synthesized `_meta`) — a
                // `--json 2>/dev/null` consumer can never silently receive a
                // different document. The warnings are in-band here, so the
                // stderr warnings block below serves text mode only.
                nestweaver_mcp::tools::set_current_db_path(db_path.to_path_buf());
                let mut value = nestweaver_mcp::tools::brain_status_json(&store, None)?;
                value["index_compatibility"] =
                    nestweaver_mcp::tools::index_compatibility_json(&store, None)?;
                let cause = if use_daemon {
                    last_daemon_bypass_cause()
                        .unwrap_or_else(|| "the daemon did not serve this request".to_string())
                } else {
                    "the daemon was explicitly bypassed (--no-daemon / NESTWEAVER_NO_DAEMON)"
                        .to_string()
                };
                nestweaver_mcp::tools::mark_brain_status_daemon_bypassed(&mut value, &cause);
                println!("{}", serde_json::to_string_pretty(&value)?);
                return Ok((EXIT_SUCCESS, None));
            } else {
                println!("Brain status:");
                print_index_compatibility(
                    &nestweaver_mcp::tools::index_compatibility_json(&store, None)?,
                    None,
                );
                println!("  Database:  {}", db_path.display());
                println!("  Vaults:    {}", vaults.len());
                // When two rows share a name + root_path we surface
                // `instance_id` so the user can tell them apart and target
                // `brain remove --instance <id>` precisely. Empty-named
                // rows (phantom registrations) are always annotated so they
                // don't render as blank lines.
                let mut name_counts: std::collections::HashMap<&str, usize> =
                    std::collections::HashMap::new();
                let inventory = nestweaver_engine::index_md::vault_inventory(&store, db_path)?;
                for v in &vaults {
                    *name_counts.entry(v.name.as_str()).or_insert(0) += 1;
                }
                for v in &vaults {
                    // nw-269: `unwrap_or_default().len()` is the same defect
                    // one layer earlier — the error never even becomes a null,
                    // it becomes an empty Vec and then a confident `0`. The
                    // MCP route logs the failure and emits null; this route
                    // silently agreed that the vault was empty.
                    // nw-366. The backfill deficit is counted from the notes
                    // this read already returned rather than by a second query,
                    // and it is `None` on the failure path for the same reason
                    // the count is `unavailable` there: a deficit derived from
                    // a read that failed is not a deficit.
                    let (vault_note_count, frontmatter_deficit) =
                        match store.list_notes(Some(&v.uid)) {
                            Ok(notes) => {
                                let deficit = notes
                                    .iter()
                                    .filter(|note| {
                                        nestweaver_store::GraphStore::
                                            note_predates_frontmatter_indexing(note)
                                    })
                                    .count() as u64;
                                (notes.len().to_string(), Some(deficit))
                            }
                            Err(error) => {
                                tracing::warn!(
                                    vault = %v.uid,
                                    "per-vault note count unavailable: {error}"
                                );
                                (render_optional_count(Some(&serde_json::Value::Null)), None)
                            }
                        };
                    let last_indexed = inventory
                        .as_array()
                        .and_then(|rows| rows.iter().find(|row| row["uid"] == v.uid))
                        .map(vault_last_indexed_text)
                        .unwrap_or_else(|| "never".into());
                    let ambiguous = name_counts.get(v.name.as_str()).copied().unwrap_or(0) > 1;
                    let unnamed = v.name.is_empty();
                    if ambiguous || unnamed {
                        let display = if unnamed {
                            format!("<unnamed: {}>", v.root_path)
                        } else {
                            v.name.clone()
                        };
                        println!(
                            "    - {display} [instance: {}] ({vault_note_count} notes, last indexed: {last_indexed})",
                            v.instance_id
                        );
                    } else {
                        println!(
                            "    - {} ({vault_note_count} notes, last indexed: {last_indexed})",
                            v.name
                        );
                    }
                    if let Some(deficit) = frontmatter_deficit.filter(|count| *count > 0) {
                        println!("{}", frontmatter_backfill_warning(&v.root_path, deficit));
                    }
                }
                println!("  Notes:     {note_count}");
                println!("  Headings:  {heading_count}");
                println!("  Sections:  {section_count}");
                println!("  Tags:      {tag_count}");
                println!("  Wikilinks: {wikilink_count}");
                println!("  Repos:     {}", repos.len());
                // One-line publication state when dirty, mirroring the
                // daemon-routed path — the "(see warning)" pointer only when
                // a warning actually follows (wedged).
                let publication = nestweaver_engine::index_publication::status(db_path);
                if let Some(line) =
                    format_index_publication_line(publication.dirty, publication.is_wedged(), false)
                {
                    println!("{line}");
                }
                // nw-121: the daemon prints an `Embedding:` block here and this
                // path printed nothing at all — same command, same database,
                // silently different answer. An omitted section reads as "no
                // such concept", so a user could not tell that semantic
                // retrieval state was simply unknown. Embedding state is
                // RUNTIME state owned by the daemon (model actually loaded,
                // device actually selected), so this path genuinely cannot
                // report it — but saying so is not the same as saying nothing.
                println!("Embedding:");
                println!(
                    "  State:            unknown (runtime state is held by the daemon; \
                     start it with `nestweaver daemon --db {} start`)",
                    db_path.display()
                );
                // Interaction tracking is opt-in (enabled via `mcp
                // --track-interactions`). InteractionTracker::new touches
                // the sidecar at startup so we can distinguish three states:
                //   - file present + scores > 0  -> enabled, accumulating
                //   - file present + scores == 0 -> enabled, no events yet
                //   - file absent                -> disabled
                match nestweaver_engine::load_interaction_data(db_path) {
                    Some(data) if !data.scores.is_empty() => {
                        println!(
                            "  interaction_tracking: enabled ({} nodes scored)",
                            data.scores.len()
                        );
                    }
                    Some(_) => {
                        println!("  interaction_tracking: enabled (no events recorded yet)");
                    }
                    None => {
                        println!(
                            "  interaction_tracking: disabled (run with --track-interactions to enable)"
                        );
                    }
                }
                // The same line the daemon-routed render prints.
                if let Some(line) =
                    nestweaver_proto::cross_repo_links_from_status_json(&serde_json::json!({
                        "cross_repo_links":
                            nestweaver_engine::cross_repo_links::cross_repo_links_status_json(
                                Some(db_path),
                            ),
                    }))
                    .as_ref()
                    .and_then(format_cross_repo_links_status)
                {
                    println!("  {line}");
                }
            }

            // Forward the SAME structured warnings the daemon-routed path
            // renders — duplicate-vault-root collisions, a wedged index
            // publication, and any kind this binary predates — through the
            // shared builder + renderer. The previous locally-derived block
            // only ever reported duplicate roots, so a wedged publication
            // produced no text output on this path at all.
            let warnings = nestweaver_mcp::tools::brain_status_warnings(&store, Some(db_path));
            eprint!("{}", format_brain_status_warnings(&warnings));

            Ok((EXIT_SUCCESS, None))
        }

        BrainCommands::StaleCheck { json, db, config } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            // nw-087: read-only command — fail `db_not_found` on a
            // missing --db before any daemon/store connect could create one.
            require_openable_db(&db_path)?;

            // ── daemon guard ──────────────────────────────────────
            let value = if let Some(value) = try_hybrid_json_rpc_checked(
                use_daemon,
                &db_path,
                config.as_deref(),
                "stale_check",
                serde_json::json!({}),
            )? {
                value
            } else {
                // nw-661: the direct route runs the SAME `tool_stale_check`
                // the daemon serves (unrestricted, `visible = None`, as this
                // route always was) and hands its document to the shared
                // renderer, so there is exactly one row builder.
                let store = open_store(Some(&db_path))?;
                direct_stale_check_document(&store, &db_path)?
            };
            Ok((render_stale_check(&value, json)?, None))
        }

        BrainCommands::Watch {
            path,
            name,
            instance,
            db,
            ignore,
            refresh_wiki_hours,
            config,
            force,
        } => {
            if let Some(code) = refuse_invalid_source_name(name.as_deref()) {
                return Ok((code, None));
            }
            if refresh_wiki_hours.is_some() && config.is_none() {
                // nw-252: a USAGE error, so EXIT_USAGE (64, EX_USAGE from
                // sysexits.h) — the same code clap's own parse failures
                // return. Exiting 1 made "you invoked this wrong" and "the
                // operation failed" indistinguishable to a caller.
                eprintln!("Error: --refresh-wiki-hours requires --config");
                return Ok((EXIT_USAGE, None));
            }
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            if !path.exists() || !path.is_dir() {
                eprintln!("Error: vault path is not a directory: {}", path.display());
                return Ok((EXIT_ERROR, None));
            }
            // `is_dir()` only needs `stat(2)`, which succeeds on a `chmod 000`
            // directory — that needs `+x` on the PARENT, not on the directory
            // itself — so the guard above passes on a vault that cannot be
            // ENUMERATED. Probing `read_dir` is the cheapest predicate that
            // actually tests the operation the refresh depends on (nw-287).
            if let Err(err) = std::fs::read_dir(&path) {
                eprintln!(
                    "Error: vault directory cannot be read: {} ({err})",
                    path.display()
                );
                return Ok((EXIT_ERROR, None));
            }
            // Only an explicit `--name` renames: without one a registered vault
            // keeps its stored name, so the engine is asked with an empty name
            // and the daemon is told the name was defaulted.
            let name_given = name.is_some();
            let vault_name = name.unwrap_or_else(|| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("vault")
                    .to_string()
            });
            let requested_name = if name_given {
                vault_name.clone()
            } else {
                String::new()
            };
            // Resolve and validate the same instance precedence as brain add,
            // brain refresh, top-level index, and top-level watch.
            let instance_id = resolve_instance_id_for_db(instance, config.as_deref(), &db_path)?;
            let instance_cfg = load_instance_config_opt(config.as_deref());
            let note_limits = instance_cfg
                .as_ref()
                .map(|c| c.indexing.note_limits())
                .unwrap_or_default();

            // nw-273: same refusal as `watch` — see the comment there for why
            // this is refused rather than restored in-process.
            if let Some(hours) = refresh_wiki_hours {
                eprintln!(
                    "Error: --refresh-wiki-hours is not implemented (requested {hours}h).\n\
                     It scheduled nothing on the daemon route, and since the watcher took \
                     its write lease it schedules nothing on the direct route either — \
                     while reporting that it had.\n\
                     Run the refresh on your own schedule instead:\n  \
                     nestweaver materialize-projects --config <path>"
                );
                return Ok((EXIT_USAGE, None));
            }

            // Respect watch config when --config is provided.
            // nw-673: taken before `watch_cfg` consumes the config.
            let cross_domain = instance_cfg
                .as_ref()
                .map(|config| config.cross_domain.clone())
                .unwrap_or_default();
            let watch_cfg = instance_cfg.map(|c| c.watch).unwrap_or_default();
            if !watch_cfg.enabled {
                out.status(
                    "Watching disabled in instance config ([watch] enabled = false). Exiting.",
                );
                return Ok((EXIT_SUCCESS, None));
            }

            let extra_patterns = parse_ignore_flag(&ignore);

            if use_daemon {
                let rt = tokio::runtime::Runtime::new()?;
                let mut client = rt.block_on(nestweaver_client::DaemonClient::connect(
                    &db_path,
                    config.as_deref(),
                ))?;
                // Absolute path: the daemon runs with CWD=/ (would watch the wrong dir).
                let vault_abs = abs_for_daemon(&path);
                let req = nestweaver_proto::WatchVaultRequest {
                    force,
                    vault_path: vault_abs.to_string_lossy().to_string(),
                    vault_name: vault_name.clone(),
                    vault_name_defaulted: !name_given,
                    instance_id: instance_id.clone(),
                    extra_ignore_patterns: extra_patterns.clone(),
                    max_note_bytes: rpc_max_note_bytes(config.as_deref(), note_limits),
                };
                let resp = rt.block_on(async {
                    client
                        .inner_mut()
                        .watch_vault(req)
                        .await
                        .map(|r| r.into_inner())
                        .map_err(daemon_status_error)
                })?;
                if !resp.ok {
                    eprintln!("Error: {}", resp.message);
                    return Ok((
                        if resp.refusal_reason
                            == nestweaver_proto::WatchVaultResponse::REFUSAL_DUPLICATE_VAULT_NAME
                        {
                            EXIT_CONFIG
                        } else {
                            EXIT_ERROR
                        },
                        None,
                    ));
                }
                out.status(&format!(
                    "Watching {} via daemon (Ctrl-C to stop)",
                    path.display()
                ));

                // Block until Ctrl-C or daemon death, then send StopWatch.
                let (tx, rx) = std::sync::mpsc::channel();
                let _ = ctrlc_handler(move || {
                    let _ = tx.send(());
                });

                wait_for_daemon_watcher(&rt, &mut client, resp.watcher_id, &db_path, &rx)?;

                stop_owned_daemon_watcher(&rt, &mut client, resp.watcher_id)?;
                out.status("Watcher stopped.");
                return Ok((EXIT_SUCCESS, None));
            }

            // nw-267 (sibling): `brain watch` runs the same direct-watcher
            // fallback as `watch` and had the same hole — a long-running
            // writer with no write lease. Fixing one route and leaving its
            // twin is the exact pattern this batch exists to stop, and the
            // PID lock file written below is a HINT to readers, not a lock:
            // it cannot survive PID reuse and an operator's `rm` erases it.
            //
            // Held for the whole watch.
            let write_lease = require_exclusive_store_access(&db_path, "brain watch")?;

            let tantivy_sidecar = tantivy_sidecar_path_for(&db_path);
            let manifests_path = nestweaver_engine::manifest_cache_path(&db_path);
            let wiki_instance_id = instance_id.clone();
            let watcher = BrainWatcher::new(&db_path, &path, instance_id, requested_name)
                .with_tantivy_index(&tantivy_sidecar)
                .with_manifests_path(&manifests_path)
                .with_extra_ignore_patterns(&extra_patterns)
                .with_note_limits(note_limits)
                .with_cross_domain_config(cross_domain)
                .with_debounce_ms(watch_cfg.debounce_ms);
            let stop = watcher.shutdown_handle();

            // Write a PID lock file so MCP servers and other readers know a
            // watcher is active and should open the database read-only.
            let lock_path = {
                let mut s = db_path.as_os_str().to_owned();
                s.push(".lock");
                std::path::PathBuf::from(s)
            };
            let _ = std::fs::write(&lock_path, std::process::id().to_string());

            // Wire Ctrl-C → shutdown_handle.stop(). Best-effort; if the
            // signal handler can't install we still run, the user just
            // has to kill the process.
            let stop_signal = stop.clone();
            let _ = ctrlc_handler(move || stop_signal.stop());

            // Spawn periodic wiki refresh thread if --refresh-wiki-hours
            // is set. The thread sleeps for N hours, calls
            // materialize_projects to re-fetch wiki sources, then loops
            // until the shutdown handle signals stop.
            if let (Some(hours), Some(config_path)) = (refresh_wiki_hours, config.as_deref()) {
                let wiki_db = db_path.clone();
                let wiki_config_path = config_path.to_path_buf();
                let wiki_stop = stop.clone();
                let wiki_instance = wiki_instance_id;
                std::thread::spawn(move || {
                    let rt = match tokio::runtime::Runtime::new() {
                        Ok(r) => r,
                        Err(e) => {
                            tracing::warn!("wiki refresh: failed to create runtime: {e}");
                            return;
                        }
                    };
                    let interval = std::time::Duration::from_secs(hours * 3600);
                    loop {
                        // Sleep in small increments so we notice shutdown quickly.
                        let deadline = std::time::Instant::now() + interval;
                        while std::time::Instant::now() < deadline {
                            if wiki_stop.is_stopped() {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_secs(5));
                        }
                        if wiki_stop.is_stopped() {
                            return;
                        }
                        tracing::info!("periodic wiki refresh triggered");
                        match rt.block_on(async {
                            let mut client = nestweaver_client::DaemonClient::connect(
                                &wiki_db,
                                Some(wiki_config_path.as_path()),
                            )
                            .await?;
                            let mut stream = client
                                .materialize_projects(
                                    wiki_config_path.to_string_lossy().as_ref(),
                                    &wiki_instance,
                                )
                                .await?;
                            let mut last_msg = String::new();
                            while let Some(progress) = stream.message().await? {
                                last_msg = progress.message;
                            }
                            Ok::<_, anyhow::Error>(last_msg)
                        }) {
                            Ok(msg) => tracing::info!("wiki refresh complete: {msg}"),
                            Err(e) => tracing::warn!("wiki refresh failed: {e}"),
                        }
                    }
                });
            }

            out.status(&format!(
                "Watching {} -> {} (Ctrl-C to stop)",
                path.display(),
                db_path.display()
            ));
            if let Err(e) = watcher.run_with_write_lease(&write_lease) {
                // nw-684 review: EVERY failure removes the PID hint written
                // above (e.g. a watcher refusing an unreadable
                // `.brainignore`), or readers keep treating the database as
                // watched by a process that has exited.
                let _ = std::fs::remove_file(&lock_path);
                if e.downcast_ref::<nestweaver_engine::vault_registration::DuplicateVaultName>()
                    .is_some()
                {
                    eprintln!("Error: watcher: {e:#}");
                    return Ok((EXIT_CONFIG, None));
                }
                // A lock failure here means another process (usually a
                // live daemon) holds the DB — name the remedy.
                let msg = format!("{e:#}");
                if let Some(hint) = watch_lock_hint(&msg, &db_path) {
                    eprintln!("Error: watcher: {msg}\nhint: {hint}");
                    return Ok((EXIT_ERROR, None));
                }
                return Err(e).context("watcher");
            }

            // BrainWatcher::run() drops its GraphStore when it returns,
            // which triggers lbug's internal cleanup. However, `launchctl
            // unload` sends SIGKILL after a short grace period (~5 s) if
            // the process hasn't exited. A small sleep here gives the OS
            // time to flush any remaining WAL pages to disk after the
            // store is dropped inside `run()`.
            std::thread::sleep(std::time::Duration::from_millis(100));

            // Clean up the lock file on orderly shutdown.
            let _ = std::fs::remove_file(&lock_path);
            out.status("Watcher stopped.");
            Ok((EXIT_SUCCESS, None))
        }

        BrainCommands::Refresh {
            path,
            name,
            instance,
            db,
            config,
            since,
            ignore,
            json,
            fail_on_skip,
        } => {
            if let Some(code) = refuse_invalid_source_name(name.as_deref()) {
                return Ok((code, None));
            }
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            if !path.exists() || !path.is_dir() {
                eprintln!("Error: vault path is not a directory: {}", path.display());
                return Ok((EXIT_ERROR, None));
            }
            // `is_dir()` only needs `stat(2)`, which succeeds on a `chmod 000`
            // directory — that needs `+x` on the PARENT, not on the directory
            // itself — so the guard above passes on a vault that cannot be
            // ENUMERATED. Probing `read_dir` is the cheapest predicate that
            // actually tests the operation the refresh depends on (nw-287).
            if let Err(err) = std::fs::read_dir(&path) {
                eprintln!(
                    "Error: vault directory cannot be read: {} ({err})",
                    path.display()
                );
                return Ok((EXIT_ERROR, None));
            }
            // Only an explicit `--name` renames: without one a registered vault
            // keeps its stored name, so the engine is asked with an empty name
            // and the daemon is told the name was defaulted.
            let name_given = name.is_some();
            let vault_name = name.unwrap_or_else(|| {
                path.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("vault")
                    .to_string()
            });
            let requested_name = if name_given {
                vault_name.clone()
            } else {
                String::new()
            };
            let extra_patterns = parse_ignore_flag(&ignore);
            let canonical = abs_for_daemon(&path);
            let note_limits = note_limits_from_config(config.as_deref())?;
            // Parse before registration discovery: an invalid timestamp must
            // not autostart a daemon or touch graph/runtime state.
            let since_time = since
                .as_deref()
                .map(|value| {
                    parse_iso8601_to_system_time(value).with_context(|| {
                        format!(
                            "invalid --since timestamp '{}': expected ISO 8601 (e.g. 2026-05-26T00:00:00Z)",
                            value
                        )
                    })
                })
                .transpose()?;
            // nw-684 Task 5c: on the direct path (`--no-daemon`) refuse over
            // an unloadable `.brainignore` before registration discovery opens
            // the store and before the write lease is taken, mirroring the
            // `brain add` pre-check. The daemon routes check it themselves.
            if !use_daemon {
                nestweaver_engine::load_brain_ignore(&path, &extra_patterns)?;
            }

            // nw-098: resolve the instance from any EXISTING registration for this
            // root before falling back to flag > config > "default".
            //
            // `resolve_instance_id` alone made a refresh with no `--instance`
            // land on the literal "default" and register a SECOND vault for a
            // root already registered under another instance. The root hash is
            // identical in both UIDs, so the tool had everything it needed to
            // know it was the same vault, and forked it anyway: note counts
            // became the SUM and `brain search` started returning duplicate
            // rows. The command documented in this repo's own CLAUDE.md did
            // this.
            let existing =
                vault_registrations_for_root(use_daemon, &db_path, config.as_deref(), &canonical)?;
            let explicit = explicit_instance_id(instance.as_deref(), config.as_deref());
            let instance_id = match existing.as_slice() {
                // Nothing registered here yet — a genuine create.
                [] => resolve_instance_id_for_db(instance, config.as_deref(), &db_path)?,
                [(registered, uid)] => match &explicit {
                    // An explicit instance that disagrees with the registration
                    // is a mistake, not an instruction to fork. Name both and
                    // refuse.
                    Some(asked) if asked != registered => {
                        eprintln!(
                            "Error: {} is already registered under instance '{registered}' ({uid}), \n\
                             but --instance/--config asked for '{asked}'.\n\
                             Refusing to create a second vault for the same root — that splits \n\
                             note counts and makes `brain search` return duplicate rows.\n\
                             help: re-run with --instance {registered} to refresh it in place, \n\
                             or use a different root path.",
                            canonical.display()
                        );
                        return Ok((EXIT_ERROR, None));
                    }
                    // Adopt the registration. This is the case the bug broke:
                    // the caller expressed no intent, so refresh what is there.
                    _ => registered.clone(),
                },
                // Already forked (this is the nw-098 damage state). An
                // explicit instance that names one of them is actionable;
                // anything else would be a guess that compounds the fork.
                many => {
                    let names = many
                        .iter()
                        .map(|(inst, _)| inst.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    match &explicit {
                        Some(asked) if many.iter().any(|(inst, _)| inst == asked) => asked.clone(),
                        Some(asked) => {
                            eprintln!(
                                "Error: {} is registered under {} instances ({names}), and \
                                 --instance/--config asked for '{asked}', which is not one of them.\n\
                                 help: pass --instance with one of: {names}",
                                canonical.display(),
                                many.len()
                            );
                            return Ok((EXIT_ERROR, None));
                        }
                        None => {
                            eprintln!(
                                "Error: {} is registered under {} instances ({names}).\n\
                                 Refusing to guess which to refresh.\n\
                                 help: pass --instance with one of: {names}",
                                canonical.display(),
                                many.len()
                            );
                            return Ok((EXIT_ERROR, None));
                        }
                    }
                }
            };

            // Compute vault UID for recording last_indexed_at.
            let v_uid = nestweaver_schema::vault_uid(&instance_id, &canonical.to_string_lossy());

            if use_daemon {
                // nw-196: the terminal `Done` event carries the skip rows the
                // `--json` payload and `--fail-on-skip` are built from.
                let mut terminal: Option<nestweaver_proto::IndexProgress> = None;
                let rt = tokio::runtime::Runtime::new()?;
                let mut client = rt.block_on(nestweaver_client::DaemonClient::connect(
                    &db_path,
                    config.as_deref(),
                ))?;
                if let Some(since_time) = since_time {
                    let since_unix_seconds = since_time
                        .duration_since(std::time::UNIX_EPOCH)
                        .context("--since timestamp predates the Unix epoch")?
                        .as_secs();
                    let req = nestweaver_proto::RefreshVaultSinceRequest {
                        vault_path: canonical.to_string_lossy().to_string(),
                        vault_name: vault_name.clone(),
                        vault_name_defaulted: !name_given,
                        extra_ignore_patterns: extra_patterns.clone(),
                        instance_id: instance_id.to_string(),
                        since_unix_seconds,
                        max_note_bytes: rpc_max_note_bytes(config.as_deref(), note_limits),
                    };
                    rt.block_on(async {
                        let stream = client
                            .inner_mut()
                            .refresh_vault_since(req)
                            .await
                            .map_err(|status| {
                                if status.code() == tonic::Code::Unimplemented {
                                    anyhow::anyhow!(
                                        "the running daemon does not support incremental vault refresh; upgrade/restart it and retry (refusing full or direct-store fallback)"
                                    )
                                } else {
                                    anyhow::anyhow!(
                                        "incremental vault refresh RPC failed (refusing direct-store fallback): {status}"
                                    )
                                }
                            })?
                            .into_inner();
                        consume_cli_index_progress(stream, |progress| {
                            let phase_name = match progress.phase {
                                5 => "Done",
                                6 => "Error",
                                _ => "Progress",
                            };
                            eprintln!("[{phase_name}] {}", progress.message);
                            if progress.phase == nestweaver_proto::Phase::Done as i32 {
                                terminal = Some(progress.clone());
                            }
                        })
                        .await
                    })?;
                } else {
                    // Route full refresh through daemon's IndexVault RPC.
                    let req = nestweaver_proto::IndexVaultRequest {
                        // Absolute path: the daemon runs with CWD=/ and would otherwise
                        // resolve a client-relative vault path against the wrong directory.
                        vault_path: canonical.to_string_lossy().to_string(),
                        vault_name: vault_name.clone(),
                        vault_name_defaulted: !name_given,
                        extra_ignore_patterns: extra_patterns.clone(),
                        instance_id: instance_id.to_string(),
                        max_note_bytes: rpc_max_note_bytes(config.as_deref(), note_limits),
                    };
                    rt.block_on(async {
                        let stream = client.inner_mut().index_vault(req).await?.into_inner();
                        consume_cli_index_progress(stream, |progress| {
                            let phase_name = match progress.phase {
                                5 => "Done",
                                6 => "Error",
                                _ => "Progress",
                            };
                            eprintln!("[{phase_name}] {}", progress.message);
                            if progress.phase == nestweaver_proto::Phase::Done as i32 {
                                terminal = Some(progress.clone());
                            }
                        })
                        .await
                    })?;
                }
                let terminal = terminal.ok_or_else(|| {
                    anyhow::anyhow!("vault refresh completed without a terminal progress payload")
                })?;
                let skipped: Vec<RefreshSkipRow> = terminal
                    .skipped_files
                    .iter()
                    .map(RefreshSkipRow::from_wire)
                    .collect();
                let unparsed: Vec<RefreshSkipRow> = terminal
                    .frontmatter_unparsed
                    .iter()
                    .map(RefreshSkipRow::from_wire)
                    .collect();
                if !json {
                    report_invalid_utf8(&terminal.invalid_utf8_notes);
                }
                return finish_vault_refresh(
                    json,
                    fail_on_skip,
                    &effective_vault_name(Some(&terminal), &vault_name),
                    since.is_some(),
                    &terminal.message,
                    &skipped,
                    &unparsed,
                    (terminal.utf8_quality_complete, &terminal.invalid_utf8_notes),
                );
            }

            // Both refresh arms below write the graph and rebuild Tantivy on
            // the direct path.
            let write_lease = require_exclusive_store_access(&db_path, "refresh a vault")?;
            let prior_derivation = {
                let store = GraphStore::open_or_create_with_authority(&db_path, &write_lease)?;
                nestweaver_engine::manifest::prepare_recreated_store_sidecars(
                    &store,
                    &db_path,
                    &instance_id,
                )?;
                invalidate_direct_vault_derivation(
                    &store,
                    &path,
                    &instance_id,
                    &extra_patterns,
                    note_limits.max_note_bytes(),
                )?
            };
            // (summary text, skip rows, frontmatter-unparsed rows), rendered by
            // `finish_vault_refresh` once the link and search rebuilds ran.
            let refresh_outcome: (
                String,
                Vec<RefreshSkipRow>,
                Vec<RefreshSkipRow>,
                (bool, Vec<String>),
            );
            // nw-1063: the name the engine registered the vault under, which
            // keeps a stored name when `--name` was omitted.
            let effective_name: String;
            let incremental = since.is_some();
            let mut full_refresh = None;
            let mut clean_incremental = false;

            if let Some(since_str) = since {
                // Incremental refresh: only re-index files modified since the
                // given timestamp.
                let since_time = since_time.expect("parsed above when --since is present");
                let result =
                    index_markdown_directory_since_with_ignore_and_write_lease_and_note_limits(
                        &path,
                        &db_path,
                        &instance_id,
                        &requested_name,
                        since_time,
                        &extra_patterns,
                        note_limits,
                        &write_lease,
                    )
                    .context("index_markdown_directory_since")?;
                require_complete_graph_publication(
                    "incremental vault refresh",
                    &result.publication,
                )?;
                clean_incremental = result.publication.disposition
                    == nestweaver_engine::manifest::GraphMutationPublicationDisposition::CommittedComplete
                    && result.publication.warnings.is_empty()
                    && !result.skipped.iter().any(nestweaver_engine::markdown_derivation::is_coverage_gap);

                // Record the indexer run timestamp.
                if let Err(e) = record_last_indexed_at(&db_path, &v_uid) {
                    tracing::warn!("failed to record last_indexed_at: {e}");
                }

                let mut message = format!(
                    "Incremental refresh of vault '{}' (since {}): \
                     checked {} file(s), updated {} note(s), dropped {} prior note(s), \
                     {} heading(s), {} section(s), {} tag(s), \
                     {} wikilink edge(s) on changed notes.",
                    result.vault_name,
                    since_str,
                    result.files_checked,
                    result.notes_updated,
                    result.notes_deleted,
                    result.headings_count,
                    result.sections_count,
                    result.tags_count,
                    result.changed_note_link_edges,
                );
                // nw-694: the skip rows themselves, as the daemon route and
                // the full-refresh summary list them, so a gap names its path.
                for row in &result.skipped {
                    message.push_str(&format!("\n  {} - {}", row.path, row.reason));
                }
                // nw-585: the same lines the daemon route appends.
                if let Some(unparsed) = nestweaver_engine::index_md::frontmatter_unparsed_summary(
                    &result.frontmatter_unparsed,
                ) {
                    message.push('\n');
                    message.push_str(&unparsed);
                }
                if !json {
                    println!("{message}");
                }
                effective_name = result.vault_name.clone();
                refresh_outcome = (
                    message,
                    result
                        .skipped
                        .iter()
                        .map(RefreshSkipRow::from_engine)
                        .collect(),
                    result
                        .frontmatter_unparsed
                        .iter()
                        .map(RefreshSkipRow::from_engine)
                        .collect(),
                    (
                        result.utf8_quality_complete,
                        result.invalid_utf8_notes.clone(),
                    ),
                );
            } else {
                // Full refresh: the markdown indexer's writable store performs
                // the old-vault cascade and replacement in one transaction.
                // Its returned delete count is therefore committed truth; a
                // failed cascade/write propagates and cannot be reported as a
                // successful dropped note.
                let result =
                    index_markdown_directory_with_ignore_and_deletion_count_and_write_lease_and_note_limits(
                        &path,
                        &db_path,
                        &instance_id,
                        &requested_name,
                        &extra_patterns,
                        note_limits,
                        &write_lease,
                    )
                    .context("index_markdown_directory")?;
                require_complete_graph_publication("full vault refresh", &result.publication)?;

                // Record the indexer run timestamp.
                if let Err(e) = record_last_indexed_at(&db_path, &v_uid) {
                    tracing::warn!("failed to record last_indexed_at: {e}");
                }

                let message = nestweaver_engine::index_md::format_markdown_refresh_summary(&result);
                if !json {
                    println!("{message}");
                }
                effective_name = result.index.vault_name.clone();
                refresh_outcome = (
                    message,
                    result
                        .index
                        .skipped
                        .iter()
                        .map(RefreshSkipRow::from_engine)
                        .collect(),
                    result
                        .index
                        .frontmatter_unparsed
                        .iter()
                        .map(RefreshSkipRow::from_engine)
                        .collect(),
                    (
                        result.utf8_quality_complete,
                        result.invalid_utf8_notes.clone(),
                    ),
                );
                full_refresh = Some(result);
            }

            // nw-675: both arms recreate notes, and the cascade took their
            // code links; rebuild them before returning.
            reconcile_code_links_direct(
                &db_path,
                &write_lease,
                config.as_deref(),
                &format!("refresh of vault {}", path.display()),
            );

            // Auto-populate Tantivy BM25 index after brain refresh so that
            // `brain search` works immediately without a manual reindex.
            let tantivy_path = tantivy_sidecar_path_for(&db_path);
            match TantivyIndex::open_or_create(&tantivy_path) {
                Ok(tantivy) => {
                    let store_for_tantivy =
                        GraphStore::open_read_only_with_authority(&db_path, &write_lease)?;
                    match tantivy.reindex_from_store(&store_for_tantivy) {
                        Ok(count) => {
                            // Full coverage may create Current. A clean --since
                            // can only retain its previously admitted Current proof.
                            if let Some(result) = &full_refresh {
                                nestweaver_engine::markdown_derivation::stamp_full_refresh_with_store(
                                    &store_for_tantivy,
                                    result,
                                    &instance_id,
                                    &extra_patterns,
                                    note_limits.max_note_bytes(),
                                )?;
                            } else if clean_incremental && let Some(prior) = &prior_derivation {
                                restore_direct_incremental_derivation(
                                    &store_for_tantivy,
                                    prior,
                                    &extra_patterns,
                                    note_limits.max_note_bytes(),
                                )?;
                            }
                            // Stdout carries only the JSON payload under --json.
                            if json {
                                eprintln!("Tantivy: indexed {count} document(s)");
                            } else {
                                println!("Tantivy: indexed {count} document(s)");
                            }
                        }
                        Err(e) => tracing::warn!("Tantivy reindex failed: {e}"),
                    }
                }
                Err(e) => tracing::warn!("Tantivy open failed: {e}"),
            }

            let (message, skipped, unparsed, (utf8_complete, invalid_utf8)) = refresh_outcome;
            if !json {
                report_invalid_utf8(&invalid_utf8);
            }
            finish_vault_refresh(
                json,
                fail_on_skip,
                &effective_name,
                incremental,
                &message,
                &skipped,
                &unparsed,
                (Some(utf8_complete), &invalid_utf8),
            )
        }

        BrainCommands::Remove {
            path,
            instance,
            db,
            config,
            json,
        } => {
            // The SAME two helpers `brain add` and `brain refresh` use, so all
            // three resolve a pinned config identically. Hand-rolling
            // `db.unwrap_or_else(default_db_path)` and `unwrap_or("default")`
            // here is what made this command ignore a config its siblings honour.
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let instance_specified = instance.is_some() || config.is_some();
            // An unscoped removal intentionally cleans all discovered rows at
            // this path. It need not choose an identity for a new mutation.
            let instance_id_owned = resolve_instance_id(instance, config.as_deref())?;
            let instance_id = instance_id_owned.as_str();

            let canonical = abs_for_daemon(&path);
            let canon_str = canonical.to_string_lossy();
            let raw_str = path.to_string_lossy();
            let v_uid_canon = nestweaver_schema::vault_uid(instance_id, &canon_str);
            let v_uid_raw = nestweaver_schema::vault_uid(instance_id, &raw_str);

            // Fetch vault list via daemon RPC (preferred) or direct store open (fallback).
            let fetch_vaults =
                |inst_filter: Option<&str>| -> anyhow::Result<Vec<nestweaver_schema::Vault>> {
                    let mut args = serde_json::json!({});
                    if let Some(inst) = inst_filter {
                        args["instance"] = serde_json::json!(inst);
                    }
                    if let Some(value) = try_hybrid_json_rpc_checked(
                        use_daemon,
                        &db_path,
                        config.as_deref(),
                        "list_vaults",
                        args,
                    )? {
                        // Was `.unwrap_or_default()`. This list decides WHICH
                        // vault gets removed, so a decode failure turning into
                        // an empty list means the command reports "no vault
                        // found" and exits successfully, having done nothing —
                        // for a destructive command, silently doing nothing on
                        // an error is its own kind of wrong answer.
                        serde_json::from_value(unwrap_hybrid_payload(value))
                            .context("decode vault list from daemon")
                    } else {
                        // Accidental daemon-unavailable fallback stays closed,
                        // and `--config` still cannot be honored by the direct
                        // store. The honored CI direct route (`use_daemon ==
                        // false` without a pinned config) is selected before
                        // that guard, matching list_projects.
                        if use_daemon || config.is_some() {
                            ensure_direct_store_fallback_allowed(&db_path, config.as_deref())?;
                        }
                        let store = GraphStore::open_read_only(&db_path).with_context(|| {
                            format!("open {} to list vaults", db_path.display())
                        })?;
                        store.list_vaults(inst_filter).map_err(Into::into)
                    }
                };

            // Helper: a stored vault matches the caller's path if any of its
            // representations (canonical, literal, tilde-expanded `~`)
            // resolve to the same absolute path. `brain add` may have
            // registered the vault with a literal `~/...` string (from a
            // config file or programmatic call) while the caller of
            // `brain remove` typically passes a shell-expanded absolute
            // path. A naive `vault_uid` lookup misses these cases even
            // though `brain status` clearly shows the row.
            let path_matches = |stored: &str| -> bool {
                if stored == "~" || stored.starts_with("~/") {
                    let Ok(expanded) = nestweaver_engine::resolve_user_path(stored) else {
                        return false;
                    };
                    if expanded.to_string_lossy() == *canon_str {
                        return true;
                    }
                    return std::fs::canonicalize(&expanded)
                        .is_ok_and(|path| path.to_string_lossy() == *canon_str);
                }
                if stored == canon_str || stored == raw_str {
                    return true;
                }
                let stored_canon = std::fs::canonicalize(stored)
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|_| stored.to_string());
                stored_canon == *canon_str
            };

            // If the caller passed `--instance`, treat it as a precise
            // selector. If the direct vault_uid lookup misses (path
            // stored under a non-canonical form like a literal `~/...`),
            // fall back to a list-scan scoped to the requested instance
            // before failing.
            //
            // If `--instance` is absent, fall back to the historical
            // ghost-row cleanup behavior: remove the default-UID row
            // plus any other row whose canonical root_path matches.
            let mut uids_to_remove: Vec<String> = Vec::new();
            if instance_specified {
                // Check if the direct UID exists in the vault list
                let instance_vaults = fetch_vaults(Some(instance_id))?;
                let has_canon = instance_vaults.iter().any(|v| v.uid == v_uid_canon);
                let has_raw = instance_vaults.iter().any(|v| v.uid == v_uid_raw);
                if has_canon {
                    uids_to_remove.push(v_uid_canon);
                } else if has_raw {
                    uids_to_remove.push(v_uid_raw);
                } else {
                    for v in &instance_vaults {
                        if path_matches(&v.root_path) {
                            uids_to_remove.push(v.uid.clone());
                        }
                    }
                }
                if uids_to_remove.is_empty() {
                    let message = format!(
                        "Error: no vault with instance '{instance_id}' found at {canon_str}.\n  \
                         Run `nestweaver brain status` to see registered vaults and their instance ids,\n  \
                         then re-run with the correct --instance (or omit --instance to clean up every row at this path)."
                    );
                    // `--json` carries the message in its document on stdout
                    // only, as `brain context` does.
                    if json {
                        print_brain_json(&brain_remove_not_found_payload(
                            &canon_str,
                            Some(instance_id),
                            &message,
                        ))?;
                    } else {
                        eprintln!("{message}");
                    }
                    return Ok((EXIT_NOT_FOUND, None));
                }
            } else {
                let all_vaults = fetch_vaults(None)?;
                for v in &all_vaults {
                    if path_matches(&v.root_path) && !uids_to_remove.contains(&v.uid) {
                        uids_to_remove.push(v.uid.clone());
                    }
                }
            }

            if uids_to_remove.is_empty() {
                // nw-587: no graph row, but the database may still remember
                // registering a vault here (one a WAL move-aside dropped).
                // Removing it on purpose means forgetting that too, or
                // `brain status` reports it as lost forever. `brain status`
                // prints this command as the way to say "dropped on purpose".
                // An unreadable sidecar must not turn a plain not-found into
                // an error: log it and fall through (`brain status` keeps
                // disclosing it until the next record rewrites the file).
                let forgotten = match nestweaver_engine::vault_registration::forget_root(
                    &db_path, &canonical,
                ) {
                    Ok(count) => count,
                    Err(error) => {
                        tracing::warn!("nw-587: vault registrations not consulted: {error:#}");
                        0
                    }
                };
                if forgotten > 0 {
                    if json {
                        print_brain_json(&brain_remove_payload(&BrainRemoveOutcome {
                            status: "registration_forgotten",
                            vault: path.file_name().and_then(|s| s.to_str()).unwrap_or("vault"),
                            path: &canon_str,
                            rows_cleaned: 0,
                            notes_dropped: 0,
                            reconciliation_failures: &[],
                            forgotten_registrations: forgotten,
                        }))?;
                    } else {
                        println!(
                            "No vault in the graph at {canon_str}; forgot {forgotten} registration(s) \
                             it had lost."
                        );
                    }
                    return Ok((EXIT_SUCCESS, None));
                }
                if json {
                    let message = format!("No vault found at {canon_str}; 0 row(s) cleaned.");
                    print_brain_json(&brain_remove_not_found_payload(&canon_str, None, &message))?;
                } else {
                    println!("No vault found at {canon_str}; 0 row(s) cleaned.");
                }
                return Ok((EXIT_NOT_FOUND, None));
            }

            let mut vault_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("vault")
                .to_string();
            // Resolve vault name from the daemon vault list instead of direct store access
            let all_known_vaults = fetch_vaults(None)?;
            for uid in &uids_to_remove {
                if let Some(v) = all_known_vaults.iter().find(|v| v.uid == *uid) {
                    vault_name.clone_from(&v.name);
                }
            }

            let rt = tokio::runtime::Runtime::new()?;
            let mut client = rt
                .block_on(nestweaver_client::DaemonClient::connect(&db_path, None))
                .context("failed to connect to daemon")?;

            let mut total_dropped = 0usize;
            let mut rows_cleaned = 0usize;
            let mut reconciliation_failures: Vec<String> = Vec::new();
            for uid in &uids_to_remove {
                match rt.block_on(client.remove_vault(uid)) {
                    Ok(resp) => {
                        if resp.committed {
                            total_dropped += resp.notes_deleted as usize;
                            rows_cleaned += 1;
                        }
                        // The daemon already rebuilt the search index as part
                        // of the removal, and already reports whether that
                        // succeeded. Its answer is the one to relay.
                        reconciliation_failures.extend(
                            resp.reconciliation_failures
                                .iter()
                                .map(|failure| failure.message.clone()),
                        );
                    }
                    Err(e) => {
                        eprintln!("Error: failed to remove vault '{uid}': {e}.");
                        return Ok((EXIT_ERROR, None));
                    }
                }
            }
            // The rebuild is the DAEMON's, and this command always routes
            // through it — `DaemonClient::connect` above autostarts one.
            //
            // nw-242: this used to open Tantivy from the CLI and rebuild it
            // here. That could never work: the daemon it just talked to holds
            // tantivy's INDEX_WRITER_LOCK for its lifetime, so
            // `open_or_create` was refused every time, and the refusal was
            // reported as "the search index could NOT be rebuilt … brain
            // search will keep returning notes from this vault" — on EVERY
            // SUCCESSFUL removal, for work the daemon had already done
            // (`rebuild_tantivy_after_mutation` in `remove_vault`).
            //
            // The concern behind it was right — a stale index after a REMOVE
            // keeps RETURNING notes from a dropped vault, which is worse than
            // the misses a stale index after an ADD causes. It was already
            // handled one layer down, and I did not check before adding a
            // second writer.
            if json {
                print_brain_json(&brain_remove_payload(&BrainRemoveOutcome {
                    status: "removed",
                    vault: &vault_name,
                    path: &canon_str,
                    rows_cleaned,
                    notes_dropped: total_dropped,
                    reconciliation_failures: &reconciliation_failures,
                    forgotten_registrations: 0,
                }))?;
                if !reconciliation_failures.is_empty() {
                    eprintln!(
                        "WARNING: {} post-commit step(s) failed, so `brain search` may keep \
                         returning notes from this vault. Run `nestweaver brain reindex-search` \
                         to clear them:\n  {}",
                        reconciliation_failures.len(),
                        reconciliation_failures.join("\n  ")
                    );
                }
            } else if reconciliation_failures.is_empty() {
                println!(
                    "Removed vault '{vault_name}' ({total_dropped} note(s) dropped, \
                     {rows_cleaned} row(s) cleaned). Search index rebuilt."
                );
            } else {
                println!(
                    "Removed vault '{vault_name}' ({total_dropped} note(s) dropped, \
                     {rows_cleaned} row(s) cleaned).\n\
                     WARNING: {} post-commit step(s) failed, so `brain search` may \
                     keep returning notes from this vault. Run \
                     `nestweaver brain reindex-search` to clear them:\n  {}",
                    reconciliation_failures.len(),
                    reconciliation_failures.join("\n  ")
                );
            }
            Ok((EXIT_SUCCESS, None))
        }

        BrainCommands::ReindexSearch { db, json } => {
            let base_db = db.unwrap_or_else(default_db_path);
            let db_path = selected_db_path(&base_db)?;
            require_openable_db(&db_path)?;

            if use_daemon {
                match tokio::runtime::Runtime::new() {
                    Ok(rt) => {
                        let connect =
                            rt.block_on(nestweaver_client::DaemonClient::connect(&base_db, None));
                        match connect {
                            Ok(mut client) => {
                                let rpc = rt.block_on(async {
                                    client
                                        .inner_mut()
                                        .reindex_search(nestweaver_proto::ReindexSearchRequest {})
                                        .await
                                        .map(|r| r.into_inner())
                                });
                                match rpc {
                                    Ok(resp) => {
                                        let sidecar = tantivy_sidecar_path_for(&db_path);
                                        if json {
                                            print_brain_json(&brain_reindex_search_payload(
                                                resp.document_count as u64,
                                                &sidecar,
                                                "daemon",
                                            ))?;
                                        } else {
                                            println!(
                                                "Tantivy reindex complete: {} document(s) at {} (via daemon)",
                                                resp.document_count,
                                                sidecar.display()
                                            );
                                        }
                                        return Ok((EXIT_SUCCESS, None));
                                    }
                                    Err(status) => {
                                        ensure_direct_store_fallback_allowed(&db_path, None)
                                            .with_context(|| {
                                                format!(
                                                    "daemon reindex RPC failed ({}); refusing direct fallback",
                                                    status.message()
                                                )
                                            })?;
                                        eprintln!(
                                            "warning: daemon reindex RPC failed ({}); falling back to direct mode",
                                            status.message()
                                        );
                                    }
                                }
                            }
                            Err(error) => {
                                ensure_direct_store_fallback_allowed(&db_path, None).with_context(
                                    || {
                                        format!(
                                            "daemon search-index connection failed ({error:#}); refusing direct fallback"
                                        )
                                    },
                                )?;
                            }
                        }
                    }
                    Err(error) => {
                        ensure_direct_store_fallback_allowed(&db_path, None).with_context(|| {
                            format!(
                                "create runtime for daemon search-index rebuild failed ({error}); refusing direct fallback"
                            )
                        })?;
                    }
                }
            }

            // `open_store` below is READ-ONLY, but `open_or_create` on the
            // sidecar is a WRITE, and Tantivy enforces a single writer via its
            // own `INDEX_WRITER_LOCK`. Against a daemon that holds it this
            // either fails with `DirectoryLockBusy` or — because that lock is
            // released whenever the daemon's writer is dropped — succeeds and
            // races it on segment and meta writes.
            //
            // The database lock is the right gate even though the contended
            // resource is the sidecar: the daemon takes the database lock for
            // its whole life, so "nobody holds the database" is what makes the
            // derived index safe to rewrite. Guarding on Tantivy's own lock
            // would only narrow the window, not close it.
            // Held across the Tantivy rebuild. This is the site the probe could not
            // protect: `open_store` below is read-only, so nothing else holds the
            // database while the sidecar is rewritten, and any client connect
            // autostarts a daemon.
            // The direct rebuild targets what the daemon would serve.
            let write_lease = require_exclusive_store_access(&db_path, "rebuild the search index")?;

            let sidecar = tantivy_sidecar_path_for(&db_path);
            let store = GraphStore::open_read_only_with_authority(&db_path, &write_lease)?;
            let idx = TantivyIndex::open_or_create(&sidecar)
                .with_context(|| format!("open tantivy at {}", sidecar.display()))?;
            let count = idx
                .reindex_from_store(&store)
                .with_context(|| "reindex Tantivy from store")?;
            if json {
                print_brain_json(&brain_reindex_search_payload(
                    count as u64,
                    &sidecar,
                    "direct",
                ))?;
            } else {
                println!(
                    "Tantivy reindex complete: {count} document(s) at {}",
                    sidecar.display()
                );
            }
            Ok((EXIT_SUCCESS, None))
        }

        BrainCommands::Search {
            query: raw_query,
            limit,
            json,
            db,
            config,
            prf,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let selected = selected_existing_database(&db_path)?;
            let absent_anchor = selected.is_none();
            if !use_daemon || !absent_anchor {
                require_existing_db(&db_path)?;
                if let Some(selected) = &selected {
                    require_openable_db(selected)?;
                }
            }
            let cfg = load_instance_config_opt(config.as_deref());
            let limit = resolve_limit(limit, cfg.as_ref(), 20);
            let finish_json =
                |result: &serde_json::Value| -> anyhow::Result<(i32, Option<String>)> {
                    if json {
                        println!("{}", serde_json::to_string_pretty(result)?);
                    } else {
                        render_brain_search_json(result)?;
                    }
                    let count = result
                        .get("results")
                        .and_then(|v| v.as_array())
                        .map_or(0, Vec::len);
                    Ok((
                        EXIT_SUCCESS,
                        Some(format!(
                            "{} results in {} (via daemon+hybrid)",
                            count,
                            format_elapsed(t0.elapsed()),
                        )),
                    ))
                };
            if use_daemon && absent_anchor {
                // The shared funnel admits a verified live replica or an
                // upstream-only read without ever creating the absent anchor.
                // Keep its admitted client; do not probe then autostart below.
                let result = try_hybrid_json_rpc_checked(
                    true,
                    &db_path,
                    config.as_deref(),
                    "brain_search",
                    serde_json::json!({"query": raw_query, "limit": limit, "prf": prf}),
                )?
                .context("brain search read did not produce a daemon answer")?;
                return finish_json(&result);
            }

            // Route through the daemon's typed `Search` RPC when running. The
            // daemon owns the writer-mode Tantivy index and shares dispatch
            // with the MCP server (`tool_brain_search`), so daemon-routed
            // searches eliminate the "Database is locked" reader fallback
            // and stay in sync with live re-indexing. The direct-disk
            // implementation below is only the honored CI direct route
            // (`use_daemon == false`). An unavailable daemon never falls
            // through; `ensure_direct_store_fallback_allowed` refuses it.
            if use_daemon {
                let rt = match tokio::runtime::Runtime::new() {
                    Ok(runtime) => Some(runtime),
                    Err(error) => {
                        ensure_direct_store_fallback_allowed(&db_path, config.as_deref())
                            .with_context(|| {
                                format!(
                                    "create runtime for brain search failed ({error}); refusing direct fallback"
                                )
                            })?;
                        None
                    }
                };
                if let Some(rt) = rt {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    match rt.block_on(nestweaver_client::hybrid::HybridClient::connect(
                        &db_path,
                        config.as_deref(),
                        &cwd,
                    )) {
                        Ok(mut hybrid) if hybrid.has_upstreams() => {
                            let params = serde_json::json!({
                                "query": raw_query,
                                "limit": limit,
                                "prf": prf,
                            });
                            match rt.block_on(hybrid.query("brain_search", &params)) {
                                Ok(result) => {
                                    return finish_json(&result);
                                }
                                Err(error) => {
                                    ensure_direct_store_fallback_allowed(
                                        &db_path,
                                        config.as_deref(),
                                    )
                                    .with_context(|| {
                                        format!(
                                            "hybrid brain search failed ({error:#}); refusing direct fallback"
                                        )
                                    })?;
                                    warn_daemon_bypassed(
                                        &db_path,
                                        "brain_search",
                                        &format!("{error:#}"),
                                    );
                                }
                            }
                        }
                        Ok(mut hybrid) => {
                            let req = nestweaver_proto::BrainSearchRequest {
                                query: raw_query.clone(),
                                limit: limit as i32,
                                response_format: None,
                                include_bodies: false,
                                prf,
                                rerank: false,
                                root: None,
                            };
                            match rt.block_on(async {
                                hybrid.inner_mut().search(req).await.map(|r| r.into_inner())
                            }) {
                                Ok(resp) => {
                                    render_brain_search_response(&resp, json)?;
                                    let stats = format!(
                                        "{} results in {} (via daemon)",
                                        resp.results.len(),
                                        format_elapsed(t0.elapsed())
                                    );
                                    return Ok((EXIT_SUCCESS, Some(stats)));
                                }
                                Err(error) => {
                                    ensure_direct_store_fallback_allowed(
                                        &db_path,
                                        config.as_deref(),
                                    )
                                    .with_context(|| {
                                        format!(
                                            "daemon brain search failed ({error:#}); refusing direct fallback"
                                        )
                                    })?;
                                    warn_daemon_bypassed(
                                        &db_path,
                                        "brain_search",
                                        &format!("{error:#}"),
                                    );
                                }
                            }
                        }
                        Err(error) => {
                            ensure_direct_store_fallback_allowed(&db_path, config.as_deref())
                                .with_context(|| {
                                    format!(
                                        "daemon configuration could not be safely honored for brain_search ({error:#}); refusing direct fallback"
                                    )
                                })?;
                            warn_daemon_bypassed(&db_path, "brain_search", &format!("{error:#}"));
                        }
                    }
                }
            }

            let store = open_store(Some(&db_path))?;
            let tantivy_path = tantivy_sidecar_path_for(&db_path);
            let tantivy = TantivyIndex::open_reader_only(&tantivy_path).ok();

            // Feature F7: PRF is enabled by the --prf flag OR `[ranking] enable_prf`.
            let prf_enabled = prf || cfg.as_ref().map(|c| c.ranking.enable_prf).unwrap_or(false);

            // Reuse the canonical MCP search implementation in-process so the
            // direct CLI, daemon, and MCP share counted search pages, logical
            // grouping, identity rules, and ranking behavior. This performs no
            // network I/O and uses the already-open direct-disk store/index.
            nestweaver_mcp::tools::set_current_db_path(db_path.clone());
            nestweaver_mcp::tools::set_current_instance_config(cfg.map(std::sync::Arc::new));
            let response = nestweaver_mcp::tools::dispatch(
                &store,
                tantivy.as_ref(),
                "brain_search",
                serde_json::json!({
                    "query": raw_query,
                    "limit": limit,
                    "prf": prf_enabled,
                }),
                None,
            );
            nestweaver_mcp::tools::set_current_instance_config(None);
            let response = response?;

            if json {
                print_json_payload(&response)?;
            } else {
                render_brain_search_json(&response)?;
            }
            let result_count = response
                .get("returned_matches")
                .and_then(|value| value.as_u64())
                .unwrap_or_else(|| {
                    response
                        .get("results")
                        .and_then(|value| value.as_array())
                        .map_or(0, |results| results.len() as u64)
                });
            let stats = format!(
                "{} results in {}",
                result_count,
                format_elapsed(t0.elapsed())
            );
            Ok((EXIT_SUCCESS, Some(stats)))
        }

        BrainCommands::Context {
            seeds,
            token_budget,
            limit,
            json,
            db,
            config: config_path,
            kinds,
            repos,
            vaults,
            path_prefix,
            tags,
            exclude_tags,
            weight_ppr,
            weight_bm25,
            weight_semantic,
            since,
            recency_weight,
            recency_half_life_days,
            inline_bodies,
            root,
            prf,
            rerank,
            intent,
            no_tests,
            prefer_instance,
            no_embed,
        } => {
            let db_path = resolve_db_with_config(db, config_path.as_deref())?;
            if let Err((code, message)) = reject_oversized_repo_selectors(&repos) {
                eprintln!("{message}");
                return Ok((code, None));
            }
            let cfg = load_instance_config_opt(config_path.as_deref());
            for weight in [weight_ppr, weight_bm25, weight_semantic]
                .into_iter()
                .flatten()
            {
                if !weight.is_finite() || weight < 0.0 {
                    anyhow::bail!(
                        "retrieval weights (weight_ppr, weight_bm25, weight_semantic) must be finite, non-negative numbers"
                    );
                }
            }
            let limit = resolve_limit(limit, cfg.as_ref(), 30);

            // Parse the optional --intent override into a `QueryIntent`.
            // Surface invalid values as a CLI error rather than silently
            // ignoring (mirrors `nestweaver context --intent`).
            let parsed_intent: Option<QueryIntent> = intent
                .as_deref()
                .map(|s| s.parse())
                .transpose()
                .map_err(|e| anyhow::anyhow!("invalid --intent value: {e}"))?;

            // Route through daemon's GetContext RPC when available and no
            // flags require direct-disk processing. `--no-tests` and
            // `--prefer-instance` are applied client-side and the daemon
            // proto does not yet carry them, so fall through to the local
            // path when either is set.
            if use_daemon && !no_tests && prefer_instance.is_none() {
                // Build params JSON — used by both hybrid and typed paths.
                let context_params = serde_json::json!({
                        "seeds": seeds,
                        "token_budget": token_budget.unwrap_or(0),
                        "limit": limit,
                        "repos": repos,
                        "vaults": vaults,
                        "kinds": kinds,
                        "path_prefix": path_prefix.clone().unwrap_or_default(),
                        "tags": tags,
                        "exclude_tags": exclude_tags,
                        // nw-670 re-review F3: null when unset, so an
                        // explicit `--weight-ppr 0` is not mistaken for it.
                        "weight_ppr": weight_ppr,
                        "weight_bm25": weight_bm25,
                        "intent": intent.clone().unwrap_or_default(),
                        "include_seeds": true,
                        "include_bodies": inline_bodies,
                        // nw-340: an absent `--root` used to be sent as `""`,
                        // which the daemon joins onto a repo-relative path and
                        // so resolves against its OWN cwd — the same wrong-tree
                        // read as omitting the key. Resolve it client-side.
                        "root": client_source_root(root.as_deref()),
                        "prf": prf,
                        "rerank": rerank,
                        "weight_semantic": if no_embed { 0.0 } else { weight_semantic.unwrap_or(0.0) },
                        // nw-295: see the twin in `project-context` — an
                        // absent filter is omitted rather than sent as `""`.
                        "recency_weight": recency_weight,
                        "recency_half_life_days": recency_half_life_days,
                });
                let mut context_params = context_params;
                for (name, value) in [("weight_ppr", weight_ppr), ("weight_bm25", weight_bm25)] {
                    if value.is_none() {
                        context_params.as_object_mut().unwrap().remove(name);
                    }
                }
                if !no_embed && weight_semantic.is_none() {
                    context_params
                        .as_object_mut()
                        .unwrap()
                        .remove("weight_semantic");
                }
                if let Some(since) = since.as_deref().filter(|s| !s.is_empty()) {
                    context_params["since"] = serde_json::json!(since);
                }

                let context_response = match try_hybrid_json_rpc_checked(
                    true,
                    &db_path,
                    config_path.as_deref(),
                    "brain_context",
                    context_params,
                ) {
                    // First: an unresolved `--repos` entry is the caller's
                    // selector, not a seed lookup, and keeps its own class.
                    Err(error) if error_is_unresolved_repo_filter(&error) => {
                        return Ok((report_unresolved_repo_filter(&error, json), None));
                    }
                    Err(error)
                        if error
                            .chain()
                            .any(|cause| cause.to_string().contains("Ambiguous")) =>
                    {
                        return Ok((report_context_lookup_failure(&error, json, &seeds), None));
                    }
                    Err(error)
                        if error.chain().any(|cause| {
                            cause
                                .to_string()
                                .contains(nestweaver_engine::query::EMPTY_SEED_CONTAINER)
                        }) =>
                    {
                        return Ok((report_brain_context_empty(&error, json, &seeds)?, None));
                    }
                    Err(error)
                        if error
                            .chain()
                            .any(|cause| cause.to_string().contains("No seeds resolved")) =>
                    {
                        return Ok((report_brain_context_not_found(&error, json, &seeds)?, None));
                    }
                    other => other?,
                };
                if let Some(result_json) = context_response {
                    // nw-969: the hybrid layer turns an upstream miss into an
                    // `Ok` not-found payload, which has no `connected`.
                    if let Some(error) = brain_context_not_found_from_payload(&result_json) {
                        let candidates = value_did_you_mean(&result_json);
                        return Ok((
                            report_brain_context_not_found_with(&error, json, &seeds, &candidates)?,
                            None,
                        ));
                    }
                    if payload_is_ambiguous(&result_json) {
                        let label = seeds.first().map(String::as_str).unwrap_or("seed");
                        return report_ambiguous_name_payload(
                            label,
                            &result_json,
                            json,
                            &mut std::io::stderr().lock(),
                        );
                    }
                    let source = hybrid_source_label(&result_json);
                    // Read the daemon's disclosure BEFORE `from_value` narrows
                    // the payload to the fields `BrainContextResult` declares —
                    // `total`, `truncated`, `truncated_by` and `_meta` are not
                    // among them, and dropping them here is what made a capped
                    // answer on this route indistinguishable from a complete one.
                    // Capture response ambiguity before the ranking type drops it.
                    let upstream = UpstreamContextDisclosure::from_wire(&result_json)
                        .with_local_publication(&db_path);
                    let result: nestweaver_engine::BrainContextResult =
                        serde_json::from_value(result_json)?;
                    let cut = match token_budget {
                        // nw-316: `false` preserves TODAY's cost for this route. Its
                        // renderer emits full nodes, so the detailed rate is the
                        // correct one here — unlike `project-context`, which
                        // renders concise and was charging this rate anyway.
                        Some(budget) => {
                            limit.min(token_budgeted_truncate(&result.connected, budget, false))
                        }
                        None => limit.min(result.connected.len()),
                    };
                    if json {
                        print_brain_context_json(&result, cut, token_budget, &upstream)?;
                    } else {
                        print_brain_context_text(&result, cut, token_budget, &upstream);
                    }
                    let node_count = result.seeds.len() + cut;
                    let stats = format!(
                        "{} nodes in {} (via {})",
                        node_count,
                        format_elapsed(t0.elapsed()),
                        source,
                    );
                    return Ok((EXIT_SUCCESS, Some(stats)));
                }
            }

            let store = open_store(Some(&db_path))?;
            // Resolved before retrieval, so an unresolvable entry is reported
            // with its class whether or not the seeds resolve.
            let repo_scope = if repos.is_empty() {
                None
            } else {
                match resolve_repo_filter(&store, &repos) {
                    Ok(scope) => Some(scope),
                    Err(error) if error_is_unresolved_repo_filter(&error) => {
                        return Ok((report_unresolved_repo_filter(&error, json), None));
                    }
                    Err(error) => return Err(error),
                }
            };
            if rerank {
                store.require_verified_embedding_identity().context(
                    "verify the database embedding identity before direct context reranking",
                )?;
            }
            let tantivy_path = tantivy_sidecar_path_for(&db_path);
            let tantivy = TantivyIndex::open_reader_only(&tantivy_path).ok();

            // Parse the instance config once (when supplied) and reuse it for
            // both Feature F8 ([response]) and Feature F6 ([ranking]).
            let instance_cfg = load_instance_config_opt(config_path.as_deref());
            // Feature F8: response tuning comes from [response] in the instance
            // config when one is supplied; otherwise the built-in defaults.
            let response_config = instance_cfg
                .as_ref()
                .map(|c| c.response.clone())
                .unwrap_or_default();
            // Feature F6: per-path ranking priors. None → no-op below.
            let ranking_config = instance_cfg
                .as_ref()
                .map(|c| c.ranking.clone())
                .filter(|r| !r.is_empty());

            // Feature F7: PRF is enabled by the --prf flag OR `[ranking] enable_prf`.
            let prf_enabled = prf
                || instance_cfg
                    .as_ref()
                    .map(|c| c.ranking.enable_prf)
                    .unwrap_or(false);

            // RFC #6: build custom HybridSearchConfig from optional CLI flags.
            // Finding #7: thread `[seed_resolution]` (with backward-compat
            // shim for legacy `[ranking].test_path_patterns`) from the
            // instance config into the search config so user overrides reach
            // `search_symbols_by_name` at seed resolution.
            let defaults = instance_cfg
                .as_ref()
                .map(|cfg| HybridSearchConfig {
                    weight_ppr: cfg.embedding.weight_ppr,
                    weight_bm25: cfg.embedding.weight_bm25,
                    weight_semantic: cfg.embedding.weight_semantic,
                    ..HybridSearchConfig::default()
                })
                .unwrap_or_default();
            let configured_seed_resolution =
                instance_cfg.as_ref().map(|c| c.seed_resolution.clone());
            let config = HybridSearchConfig {
                weight_ppr: weight_ppr.unwrap_or(defaults.weight_ppr),
                weight_bm25: weight_bm25.unwrap_or(defaults.weight_bm25),
                weight_semantic: if no_embed {
                    0.0
                } else {
                    weight_semantic.unwrap_or(defaults.weight_semantic)
                },
                prf: prf_enabled,
                seed_resolution: configured_seed_resolution
                    .unwrap_or_else(|| defaults.seed_resolution.clone()),
                ..defaults
            };

            let aliases = load_alias_sidecar(&db_path);
            // Thread the parsed `--intent` override (if any) into the PPR
            // engine. None → engine auto-detects from seed kinds, matching
            // historical behavior.
            match build_brain_context_hybrid_with_aliases(
                &store,
                &seeds,
                tantivy.as_ref(),
                &config,
                &aliases,
                Some(&db_path),
                parsed_intent,
                None,
                None,
            ) {
                Ok(mut result) => {
                    // Feature F6: apply per-path ranking priors (dampen/boost)
                    // from `[ranking]` in the instance config, if supplied.
                    // Applied AFTER fusion on the final relevance, BEFORE the
                    // sort/truncation below. No config → no-op.
                    if let Some(ranking) = ranking_config.as_ref() {
                        nestweaver_engine::apply_ranking_priors(&mut result.seeds, ranking);
                        nestweaver_engine::apply_ranking_priors(&mut result.connected, ranking);
                        result.connected.sort_by(|a, b| {
                            b.relevance
                                .partial_cmp(&a.relevance)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                    }

                    // nw-405: resolve the scope flags to CONCRETE container
                    // UIDs BEFORE filtering anything, mirroring
                    // `tool_brain_context`. Resolution sits outside the
                    // per-list closure so an unresolvable entry is one ERROR
                    // for the command rather than a predicate that silently
                    // matches nothing on both lists — and it is the same
                    // resolver, so this route and the daemon route can no
                    // longer answer differently for one flag value.
                    let vault_scope = if vaults.is_empty() {
                        None
                    } else {
                        Some(resolve_vault_filter(&store, &vaults)?)
                    };

                    // RFC #2: apply post-PPR filters when any filter flag was set.
                    let filter_kinds_lower: Vec<String> =
                        kinds.iter().map(|k| k.to_lowercase()).collect();
                    let apply_filters = |nodes: &mut Vec<nestweaver_engine::BrainNode>| {
                        if !filter_kinds_lower.is_empty() {
                            nodes.retain(|n| {
                                let kind_lower = n.kind.to_lowercase();
                                filter_kinds_lower
                                    .iter()
                                    .any(|k| kind_lower.starts_with(k.as_str()))
                            });
                        }
                        if let Some(ref repo_uids) = repo_scope {
                            retain_nodes_in_repos(nodes, repo_uids);
                        }
                        if let Some(ref vault_uids) = vault_scope {
                            retain_nodes_in_vaults(nodes, vault_uids);
                        }
                        if let Some(ref prefix) = path_prefix {
                            retain_nodes_under_path_prefix(nodes, prefix.as_str());
                        }
                    };
                    apply_filters(&mut result.seeds);
                    apply_filters(&mut result.connected);

                    // `--no-tests`: drop rows whose location matches any
                    // configured seed-resolution path rule (prefix or
                    // suffix). Distinct from the soft deboost the ranking
                    // pass already applied — this removes the rows entirely
                    // so a strict-prod caller never sees them.
                    if no_tests {
                        let rules = &config.seed_resolution.path_deboost;
                        if !rules.is_empty() {
                            let is_test_path = |loc: &str| -> bool {
                                let lower = loc.to_lowercase();
                                rules.iter().any(|r| match (&r.prefix, &r.suffix) {
                                    (Some(prefix), None) => {
                                        let needle = prefix.trim_start_matches('/').to_lowercase();
                                        !needle.is_empty() && lower.contains(&needle)
                                    }
                                    (None, Some(suffix)) => loc.ends_with(suffix.as_str()),
                                    _ => false,
                                })
                            };
                            let drop_tests = |nodes: &mut Vec<nestweaver_engine::BrainNode>| {
                                nodes.retain(|n| !is_test_path(&n.location));
                            };
                            drop_tests(&mut result.seeds);
                            drop_tests(&mut result.connected);
                        }
                    }

                    // `--prefer-instance <id>`: scope ranking to a single
                    // instance_id. UIDs encode the owning instance as a
                    // delimited segment: `note:vlt:<inst>:<hash>:...`,
                    // `sym:repo:<inst>:<hash>:...`, `repo:<inst>:<hash>`,
                    // etc. Matching on `:<inst>:` is robust to a partially-
                    // merged DB where some symbol UIDs still encode the
                    // pre-merge repo UID — both the old and new forms still
                    // carry an `:<inst>:` segment that uniquely identifies
                    // the instance, and the leading and trailing colons
                    // prevent accidental substring collisions with hashes.
                    if let Some(ref target) = prefer_instance {
                        let needle = format!(":{target}:");
                        let filter_inst = |nodes: &mut Vec<nestweaver_engine::BrainNode>| {
                            nodes.retain(|n| n.uid.contains(needle.as_str()));
                        };
                        filter_inst(&mut result.seeds);
                        filter_inst(&mut result.connected);
                    }

                    // tags filter: keep only note/section nodes tagged with any of these.
                    //
                    // nw-407: Symbol nodes used to be kept UNCONDITIONALLY
                    // here ("no tag concept for code"), which made `--tags` an
                    // EXPANSION rather than a filter. Measured on the live
                    // graph at one seed and budget: with `--tags security` the
                    // result was n=71 of which 70 were Symbols and ONE was a
                    // tagged Note; without it, n=30 with 22 of 30 vault
                    // content. Adding the filter GREW the result 30 -> 71 and
                    // drove the tagged share from 22/30 to 1/71.
                    //
                    // The budget leg is why this is not cosmetic: the
                    // pass-through happens before the token budget is spent,
                    // so untagged symbols eat the budget the tagged notes were
                    // asked for. "No tag concept for code" means a symbol
                    // cannot SATISFY a tag scope, not that it is exempt from
                    // one — the old comment documented the mechanism and never
                    // the consequence.
                    if !tags.is_empty() {
                        let tagged_notes = store
                            .list_note_uids_with_tags(&tags)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let tagged_sections = store
                            .list_section_uids_with_tags(&tags)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let filter_tagged = |nodes: &mut Vec<nestweaver_engine::BrainNode>| {
                            retain_tagged_nodes(nodes, &tagged_notes, &tagged_sections);
                        };
                        filter_tagged(&mut result.seeds);
                        filter_tagged(&mut result.connected);
                    }

                    // exclude_tags filter: remove note/section nodes tagged with any of these.
                    if !exclude_tags.is_empty() {
                        let excluded_notes = store
                            .list_note_uids_with_tags(&exclude_tags)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let excluded_sections = store
                            .list_section_uids_with_tags(&exclude_tags)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let filter_excluded = |nodes: &mut Vec<nestweaver_engine::BrainNode>| {
                            nodes.retain(|item| {
                                !excluded_notes.contains(&item.uid)
                                    && !excluded_sections.contains(&item.uid)
                            });
                        };
                        filter_excluded(&mut result.seeds);
                        filter_excluded(&mut result.connected);
                    }

                    // since filter: hard filter Note/Section nodes by modified_at.
                    if let Some(ref since_ts) = since {
                        let recent_notes = store
                            .list_note_uids_modified_since(since_ts)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let recent_sections = store
                            .list_section_uids_modified_since(since_ts)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let filter_since = |nodes: &mut Vec<nestweaver_engine::BrainNode>| {
                            nodes.retain(|item| {
                                if item.kind.to_lowercase().contains("symbol") {
                                    return true;
                                }
                                recent_notes.contains(&item.uid)
                                    || recent_sections.contains(&item.uid)
                            });
                        };
                        filter_since(&mut result.seeds);
                        filter_since(&mut result.connected);
                    }

                    // recency bias: soft boost based on note modified_at age.
                    if recency_weight > 0.0 {
                        apply_recency_bias_cli(
                            &store,
                            &mut result.connected,
                            recency_weight,
                            recency_half_life_days,
                        );
                        apply_recency_bias_cli(
                            &store,
                            &mut result.seeds,
                            recency_weight,
                            recency_half_life_days,
                        );
                    }

                    // Feature F17: rerank the top-N retrieved candidates. OFF by
                    // default → byte-identical output. Applied AFTER fusion +
                    // F6 priors + filters, BEFORE truncation. The default scorer
                    // is a transparent monotonic heuristic (NOT a validated nDCG
                    // win); an optional `<db>.rerank.json` learned-weights file
                    // is used if present and version-matched. Reranking only
                    // reorders an already-retrieved set; recall is unchanged.
                    if rerank {
                        let reranker = nestweaver_engine::select_reranker(Some(&db_path));
                        nestweaver_engine::rerank(
                            &mut result.connected,
                            reranker.as_ref(),
                            &store,
                            nestweaver_engine::RERANK_DEFAULT_TOP_N,
                        );
                    }

                    // Feature F8: embed high-relevance bodies inline when the
                    // caller opted in. Off by default → output unchanged.
                    if inline_bodies {
                        let root = root.clone().unwrap_or_else(|| {
                            PathBuf::from(nestweaver_engine::query::OWNING_REPO_SOURCE_ROOT)
                        });
                        nestweaver_engine::populate_inline_bodies(
                            &store,
                            &mut result.connected,
                            &root,
                            response_config.inline_body_threshold,
                            response_config.inline_max_body_tokens,
                            token_budget,
                            // Local CLI reads from the working tree; no bare-clone
                            // resolver, so bodies come from the FilesystemReader.
                            None,
                        );
                    }

                    // Apply both the count and token caps; neither discards the other.
                    let cut = match token_budget {
                        // nw-316: `false` preserves TODAY's cost for this route. Its
                        // renderer emits full nodes, so the detailed rate is the
                        // correct one here — unlike `project-context`, which
                        // renders concise and was charging this rate anyway.
                        Some(budget) => {
                            limit.min(token_budgeted_truncate(&result.connected, budget, false))
                        }
                        None => limit.min(result.connected.len()),
                    };
                    let node_count = result.seeds.len() + cut;
                    // Direct route: `result.connected` is the pre-cut list this
                    // process built, so there is no upstream to defer to and the
                    // local length IS the honest total.
                    let upstream =
                        UpstreamContextDisclosure::default().with_local_publication(&db_path);
                    if json {
                        print_brain_context_json(&result, cut, token_budget, &upstream)?;
                    } else {
                        print_brain_context_text(&result, cut, token_budget, &upstream);
                    }
                    let stats = format!("{} nodes in {}", node_count, format_elapsed(t0.elapsed()));
                    Ok((EXIT_SUCCESS, Some(stats)))
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg.contains("Ambiguous") {
                        Ok((report_context_lookup_failure(&e, json, &seeds), None))
                    } else if msg.contains(nestweaver_engine::query::EMPTY_SEED_CONTAINER) {
                        Ok((report_brain_context_empty(&e, json, &seeds)?, None))
                    } else if msg.contains("No seeds resolved") {
                        // nw-113: the same envelope, and so the same
                        // suggestions, as the `brain_context` tool.
                        let e = nestweaver_mcp::tools::seeds_not_found(
                            &store,
                            e,
                            &seeds,
                            &["No seeds resolved."],
                            None,
                        );
                        Ok((report_brain_context_not_found(&e, json, &seeds)?, None))
                    } else {
                        eprintln!("Error: {msg}");
                        Ok((EXIT_ERROR, None))
                    }
                }
            }
        }

        BrainCommands::BrokenLinks {
            max_suggestions,
            limit,
            offset,
            json,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let cfg = load_instance_config_opt(config.as_deref());
            let limit = resolve_limit(limit, cfg.as_ref(), 50);

            if let Some(value) = try_hybrid_json_rpc_checked(
                use_daemon,
                &db_path,
                config.as_deref(),
                "brain_broken_links",
                serde_json::json!({
                    "max_suggestions": max_suggestions,
                    "limit": limit,
                    "offset": offset,
                }),
            )? {
                if json {
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    render_broken_links_payload(&value, offset)?;
                }
                return Ok((EXIT_SUCCESS, None));
            }

            let store = open_store(Some(&db_path))?;
            // The same payload builder the MCP tool uses, so the two routes
            // cannot disagree about which links are broken.
            let value =
                nestweaver_engine::broken_links_payload(&store, max_suggestions, offset, limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                render_broken_links_payload(&value, offset)?;
            }
            let stats = format!(
                "{} link(s) in {}",
                value["returned"].as_u64().unwrap_or(0),
                format_elapsed(t0.elapsed())
            );
            Ok((EXIT_SUCCESS, Some(stats)))
        }

        BrainCommands::Orphans {
            vault,
            path_prefix,
            allow,
            limit,
            json,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let cfg = load_instance_config_opt(config.as_deref());
            let limit = resolve_limit(limit, cfg.as_ref(), 50);

            {
                let mut args = serde_json::json!({});
                if let Some(ref v) = vault {
                    args["vault"] = serde_json::json!(v);
                }
                if let Some(ref p) = path_prefix {
                    args["path_prefix"] = serde_json::json!(p);
                }
                if !allow.is_empty() {
                    args["allowlist"] = serde_json::json!(allow);
                }
                args["limit"] = serde_json::json!(limit);
                if let Some(value) = try_hybrid_json_rpc_checked(
                    use_daemon,
                    &db_path,
                    config.as_deref(),
                    "brain_orphan_documents",
                    args,
                )? {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&value)?);
                    } else if let Some(arr) = value.get("orphans") {
                        let orphans: Vec<nestweaver_engine::OrphanDocument> =
                            serde_json::from_value(arr.clone())?;
                        if orphans.is_empty() {
                            println!("No orphan documents found.");
                        } else {
                            // nw-097 class: daemon carries `total`; printing
                            // only the shown count hid 607 orphans behind 50.
                            let total = value.get("total").and_then(|v| v.as_u64());
                            match total {
                                Some(tot) if tot > orphans.len() as u64 => {
                                    println!("Orphan documents ({} of {tot}):", orphans.len())
                                }
                                _ => println!("Orphan documents ({}):", orphans.len()),
                            }
                            for o in &orphans {
                                println!("  {} — {}", o.title, o.file_path);
                            }
                        }
                    }
                    return Ok((EXIT_SUCCESS, None));
                }
            }

            require_existing_db(&db_path)?;
            let store = open_store(Some(&db_path))?;
            let all_orphans = nestweaver_engine::orphan_documents(
                &store,
                vault.as_deref(),
                path_prefix.as_deref(),
                &allow,
            )?;
            let total = all_orphans.len();
            let orphans: Vec<_> = all_orphans.into_iter().take(limit).collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "orphans": orphans,
                        "total": total,
                        "returned": orphans.len(),
                    }))?
                );
            } else if orphans.is_empty() {
                println!("No orphan documents found.");
            } else {
                println!("Orphan documents ({} of {total}):", orphans.len());
                for o in &orphans {
                    println!("  {} — {}", o.title, o.file_path);
                }
            }
            let stats = format!(
                "{} orphan(s) in {}",
                orphans.len(),
                format_elapsed(t0.elapsed())
            );
            Ok((EXIT_SUCCESS, Some(stats)))
        }

        BrainCommands::TopicClusters {
            resolution,
            limit,
            json,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let cfg = load_instance_config_opt(config.as_deref());
            let limit = resolve_limit(limit, cfg.as_ref(), 50);

            if let Some(value) = try_hybrid_json_rpc_checked(
                use_daemon,
                &db_path,
                config.as_deref(),
                "brain_topic_clusters",
                serde_json::json!({ "resolution": resolution, "limit": limit }),
            )? {
                if json {
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else if let Some(arr) = value.get("clusters") {
                    let clusters: Vec<nestweaver_engine::TopicCluster> =
                        serde_json::from_value(arr.clone())?;
                    if clusters.is_empty() {
                        println!("No topic clusters found.");
                    } else {
                        println!(
                            "Topic clusters ({} of {}):",
                            clusters.len(),
                            value["total"]
                                .as_u64()
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "unknown".into())
                        );
                        for c in &clusters {
                            println!(
                                "  [{}] {} ({} note(s))",
                                c.cluster_id,
                                c.label,
                                c.members.len()
                            );
                        }
                    }
                }
                return Ok((EXIT_SUCCESS, None));
            }

            require_existing_db(&db_path)?;
            let store = open_store(Some(&db_path))?;
            let all_clusters = nestweaver_engine::topic_clusters(&store, resolution)?;
            let total = all_clusters.len();
            let clusters: Vec<_> = all_clusters.into_iter().take(limit).collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "clusters": clusters,
                        "total": total,
                        "returned": clusters.len(),
                        "truncated": clusters.len() < total,
                    }))?
                );
            } else if clusters.is_empty() {
                println!("No topic clusters found.");
            } else {
                println!("Topic clusters ({} of {total}):", clusters.len());
                for c in &clusters {
                    println!(
                        "  [{}] {} ({} note(s))",
                        c.cluster_id,
                        c.label,
                        c.members.len()
                    );
                }
            }
            let stats = format!(
                "{} cluster(s) in {}",
                clusters.len(),
                format_elapsed(t0.elapsed())
            );
            Ok((EXIT_SUCCESS, Some(stats)))
        }

        BrainCommands::TagGraph {
            tag,
            limit,
            json,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let cfg = load_instance_config_opt(config.as_deref());
            let limit = resolve_limit(limit, cfg.as_ref(), 50);

            {
                let mut args = serde_json::json!({ "limit": limit });
                if let Some(ref t) = tag {
                    args["tag"] = serde_json::json!(t);
                }
                if let Some(value) = try_hybrid_json_rpc_checked(
                    use_daemon,
                    &db_path,
                    config.as_deref(),
                    "brain_tag_graph",
                    args,
                )? {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&value)?);
                    } else if tag.is_some() {
                        // Single-tag mode: value is a TagGraph directly.
                        let returned = value["co_occurring"].as_array().map(|rows| rows.len());
                        let total = value["co_occurring_total"].as_u64();
                        let lower_bound = value["count_relation"] == "gte";
                        let tg: nestweaver_engine::TagGraph = serde_json::from_value(value)?;
                        if let (Some(returned), Some(total)) = (returned, total) {
                            println!(
                                "Co-occurring tags ({returned} of {}{total}):",
                                if lower_bound { "at least " } else { "" }
                            );
                        }
                        println!("#{} — {} note(s)", tg.tag, tg.count);
                        if tg.co_occurring.is_empty() {
                            println!("  no co-occurring tags");
                        } else {
                            println!("  co-occurring:");
                            for c in &tg.co_occurring {
                                println!("    #{} ({})", c.tag, c.count);
                            }
                        }
                    } else if let Some(arr) = value.get("tags") {
                        // All-tags mode.
                        let graphs: Vec<nestweaver_engine::TagGraph> =
                            serde_json::from_value(arr.clone())?;
                        if graphs.is_empty() {
                            println!("no tags");
                        } else {
                            println!(
                                "Tags ({} of {}{}):",
                                graphs.len(),
                                if value["total_relation"] == "gte" {
                                    "at least "
                                } else {
                                    ""
                                },
                                value["total"]
                                    .as_u64()
                                    .map(|n| n.to_string())
                                    .unwrap_or_else(|| "unknown".into())
                            );
                            for tg in &graphs {
                                let co = if tg.co_occurring.is_empty() {
                                    "—".to_string()
                                } else {
                                    tg.co_occurring
                                        .iter()
                                        .map(|c| format!("#{} ({})", c.tag, c.count))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                };
                                println!("#{} ({}) → {}", tg.tag, tg.count, co);
                            }
                        }
                    }
                    return Ok((EXIT_SUCCESS, None));
                }
            }

            require_existing_db(&db_path)?;
            let store = open_store(Some(&db_path))?;
            match tag {
                Some(tag) => {
                    let mut tg = nestweaver_engine::tag_graph(&store, &tag)?;
                    let total = tg.co_occurring.len();
                    let descendants_total = tg.descendants.len();
                    tg.co_occurring.truncate(limit);
                    tg.descendants.truncate(limit);
                    if json {
                        let mut value = serde_json::to_value(&tg)?;
                        value["co_occurring_total"] = serde_json::json!(total);
                        value["descendants_total"] = serde_json::json!(descendants_total);
                        value["truncated"] = serde_json::json!(
                            tg.co_occurring.len() < total
                                || tg.descendants.len() < descendants_total
                        );
                        println!("{}", serde_json::to_string_pretty(&value)?);
                    } else {
                        println!("#{} — {} note(s)", tg.tag, tg.count);
                        println!("Co-occurring tags ({} of {total}):", tg.co_occurring.len());
                        if tg.co_occurring.is_empty() {
                            println!("  no co-occurring tags");
                        } else {
                            println!("  co-occurring:");
                            for c in &tg.co_occurring {
                                println!("    #{} ({})", c.tag, c.count);
                            }
                        }
                    }
                }
                None => {
                    let all_graphs = nestweaver_engine::tag_graph_all(&store)?;
                    let total = all_graphs.len();
                    let graphs: Vec<_> = all_graphs.into_iter().take(limit).collect();
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "tags": graphs,
                                "total": total,
                                "returned": graphs.len(),
                                "truncated": graphs.len() < total,
                            }))?
                        );
                    } else if graphs.is_empty() {
                        println!("no tags");
                    } else {
                        println!("Tags ({} of {total}):", graphs.len());
                        for tg in &graphs {
                            let co = if tg.co_occurring.is_empty() {
                                "—".to_string()
                            } else {
                                tg.co_occurring
                                    .iter()
                                    .map(|c| format!("#{} ({})", c.tag, c.count))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            };
                            println!("#{} ({}) → {}", tg.tag, tg.count, co);
                        }
                    }
                }
            }
            Ok((EXIT_SUCCESS, None))
        }

        BrainCommands::DocStats {
            top_tags_limit,
            json,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;

            if let Some(value) = try_hybrid_json_rpc_checked(
                use_daemon,
                &db_path,
                config.as_deref(),
                "brain_doc_stats",
                serde_json::json!({ "top_tags_limit": top_tags_limit }),
            )? {
                if json {
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    let stats: nestweaver_engine::DocStats = serde_json::from_value(value)?;
                    for line in doc_stats_text_lines(&stats) {
                        println!("{line}");
                    }
                }
                return Ok((EXIT_SUCCESS, None));
            }

            require_existing_db(&db_path)?;
            let store = open_store(Some(&db_path))?;
            let stats = nestweaver_engine::doc_stats(&store, top_tags_limit)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
            } else {
                for line in doc_stats_text_lines(&stats) {
                    println!("{line}");
                }
            }
            Ok((EXIT_SUCCESS, None))
        }

        BrainCommands::Diff {
            repo,
            since_sha,
            limit,
            json,
            db,
            config,
        } => {
            let db_path = resolve_db_with_config(db, config.as_deref())?;
            let mut args = serde_json::json!({ "repo": repo });
            if let Some(sha) = since_sha.as_deref() {
                args["since_sha"] = serde_json::json!(sha);
            }
            if let Some(limit) = limit {
                args["limit"] = serde_json::json!(limit);
            }
            // Mirrors `backlinks`/`note get`: daemon route first via the
            // shared JSON-RPC dispatch, falling back to the same
            // `nestweaver_mcp::tools::dispatch` the daemon and MCP routes
            // call, so all three surfaces answer from one implementation.
            //
            // nw-553: an unresolvable `repo` used to fall through the bare `?`
            // to the generic Internal-error path (exit 1, empty stdout). Same
            // catch `blast-radius`/`hubs`/`bridges` use, calling the shared
            // classifier/reporter rather than re-deriving the not-found shape.
            let payload = match try_hybrid_json_rpc_checked(
                use_daemon,
                &db_path,
                config.as_deref(),
                "brain_diff",
                args.clone(),
            ) {
                Err(error) if error_is_unresolved_repo_filter(&error) => {
                    return Ok((report_unresolved_repo_filter(&error, json), None));
                }
                Err(error) => return Err(error),
                Ok(Some(value)) => value,
                Ok(None) => {
                    require_existing_db(&db_path)?;
                    let store = open_store(Some(&db_path))?;
                    match nestweaver_mcp::tools::dispatch(&store, None, "brain_diff", args, None) {
                        Err(error) if error_is_unresolved_repo_filter(&error) => {
                            return Ok((report_unresolved_repo_filter(&error, json), None));
                        }
                        Err(error) => return Err(error),
                        Ok(value) => value,
                    }
                }
            };
            if json {
                print_json_payload(&payload)?;
            } else {
                println!(
                    "Diff for {}: {} -> {}",
                    payload["repo"].as_str().unwrap_or(&repo),
                    payload["base_sha"].as_str().unwrap_or("?"),
                    payload["head_sha"].as_str().unwrap_or("?")
                );
                if let Some(message) = payload["message"].as_str() {
                    println!("{message}");
                } else {
                    println!(
                        "  {} added, {} modified, {} deleted",
                        payload["files_added"].as_u64().unwrap_or(0),
                        payload["files_modified"].as_u64().unwrap_or(0),
                        payload["files_deleted"].as_u64().unwrap_or(0),
                    );
                    if let Some(symbols) = payload["affected_symbols"].as_array()
                        && !symbols.is_empty()
                    {
                        println!(
                            "Affected symbols ({} of {}):",
                            symbols.len(),
                            payload["affected_symbol_count"]
                                .as_u64()
                                .map(|n| n.to_string())
                                .unwrap_or_else(|| "unknown".into())
                        );
                        for sym in symbols {
                            println!(
                                "  {} [{}] {}:{}",
                                sym["name"].as_str().unwrap_or("?"),
                                sym["kind"].as_str().unwrap_or("?"),
                                sym["file_path"].as_str().unwrap_or("?"),
                                sym["start_line"].as_u64().unwrap_or(0)
                            );
                        }
                    }
                }
            }
            Ok((EXIT_SUCCESS, None))
        }
    }
}

/// One `brain refresh` skip row, from either route (nw-196).
pub(crate) struct RefreshSkipRow {
    path: String,
    reason_code: String,
    detail: String,
    observed_bytes: Option<u64>,
    limit_bytes: Option<u64>,
    excluded_by_request: bool,
    /// nw-959: whether this row is a coverage loss, from the engine's one
    /// predicate (`skip_degrades_coverage`). Drives `coverage_status` and
    /// `--fail-on-skip`, so this route cannot disagree with the summary, MCP
    /// and daemon.
    degrades_coverage: bool,
}

impl RefreshSkipRow {
    fn from_wire(row: &nestweaver_proto::IndexSkipDetail) -> Self {
        Self {
            path: row.path.clone(),
            reason_code: row.reason_code.clone(),
            detail: row.detail.clone(),
            observed_bytes: row.observed_bytes,
            limit_bytes: row.limit_bytes,
            excluded_by_request: nestweaver_engine::index_md::skip_wire_excluded_by_request(
                &row.reason_code,
                &row.detail,
            ),
            // The wire row carries the code and the reason, so the flag is
            // computed here from them; a missing or unknown code degrades.
            degrades_coverage: nestweaver_engine::index_md::skip_wire_degrades_coverage(
                &row.reason_code,
                &row.detail,
            ),
        }
    }

    fn from_engine(row: &nestweaver_engine::index_md::SkippedFile) -> Self {
        Self {
            path: row.path.clone(),
            reason_code: serde_json::to_value(row.reason_code)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_else(|| "other".to_string()),
            detail: row.reason.clone(),
            observed_bytes: row.observed_bytes,
            limit_bytes: row.limit_bytes,
            excluded_by_request: nestweaver_engine::index_md::skip_excluded_by_request(
                row.reason_code,
                &row.reason,
            ),
            degrades_coverage: nestweaver_engine::index_md::skip_degrades_coverage(
                row.reason_code,
                &row.reason,
            ),
        }
    }

    fn to_json(&self, with_request_flag: bool) -> serde_json::Value {
        let mut row = serde_json::json!({
            "path": self.path,
            "reason_code": self.reason_code,
            "detail": self.detail,
            "observed_bytes": self.observed_bytes,
            "limit_bytes": self.limit_bytes,
        });
        if with_request_flag {
            row["excluded_by_request"] = self.excluded_by_request.into();
        }
        row
    }
}

/// nw-661: the direct (no-daemon) `stale-check` document — the shared
/// `stale_check` tool's own payload, so the two CLI routes cannot drift.
///
/// A store that cannot be read fails here rather than rendering as
/// `No repos indexed.`: a freshness gate that cannot answer must not pass.
pub(crate) fn direct_stale_check_document(
    store: &nestweaver_store::GraphStore,
    db_path: &std::path::Path,
) -> anyhow::Result<serde_json::Value> {
    // The tool reads the resolver-generation evidence next to the database.
    nestweaver_mcp::tools::set_current_db_path(db_path.to_path_buf());
    nestweaver_mcp::tools::dispatch_cli(store, None, "stale_check", serde_json::json!({}), None)
}

/// Rebuild the `stale-check --json` document from the tool payload: the hybrid
/// `_meta` envelope (whose background `stale_repos` verdict could contradict
/// the tool's fresh `any_stale`) is replaced by top-level URL lists computed
/// from the actual rows.
fn normalize_stale_check(value: &serde_json::Value) -> serde_json::Value {
    let urls_where = |field: &str| -> Vec<serde_json::Value> {
        value
            .get("repos")
            .and_then(|v| v.as_array())
            .map(|repos| {
                repos
                    .iter()
                    .filter(|r| r[field].as_bool().unwrap_or(false))
                    .filter_map(|r| r["url"].as_str().map(serde_json::Value::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let any_stale = value
        .get("any_stale")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // Falls back to `any_stale` only for an older daemon that does not send
    // the field — never silently reports "nothing to do".
    let any_needs_reindex = value
        .get("any_needs_reindex")
        .and_then(|v| v.as_bool())
        .unwrap_or(any_stale);
    serde_json::json!({
        "repo_count": value.get("repo_count").cloned().unwrap_or(serde_json::json!(0)),
        "any_stale": any_stale,
        "any_needs_reindex": any_needs_reindex,
        // nw-163: behind-HEAD only; `needs_reindex_repos` is the actionable
        // set (it also names `incomplete` and `missing` repos).
        "stale_repos": urls_where("is_stale"),
        "needs_reindex_repos": urls_where("needs_reindex"),
        // nw-370: NOT folded into `stale_repos` — that key means behind-HEAD
        // here and generation-stale on `hub_nodes`. Read from the row's own
        // verdict rather than recomputed: the client refuses a
        // version-mismatched daemon, so the reply is this binary's own tool.
        "resolver_stale_repos": urls_where("resolver_stale"),
        "incomplete_repos": urls_where("index_incomplete"),
        "repos": value.get("repos").cloned().unwrap_or_else(|| serde_json::json!([])),
    })
}

/// nw-1115. The stderr warnings for a normalized `stale-check` document.
///
/// A generation-stale row that never recorded an indexed commit (or reads
/// `incomplete`) is an interrupted first index, not an old resolver: it gets
/// the incomplete-index note and a plain `index` remedy. Rows with an indexed
/// commit keep the resolver note and its `--force` remedy.
fn stale_check_warnings(normalized: &serde_json::Value) -> Vec<String> {
    let rows = normalized["repos"].as_array().cloned().unwrap_or_default();
    let (mut unfinished, mut resolver) = (Vec::new(), Vec::new());
    for row in rows.iter().filter(|r| {
        (r["resolver_stale"].as_bool().unwrap_or(false)
            || r["index_incomplete"].as_bool().unwrap_or(false)
            || r["status"].as_str() == Some("incomplete"))
            && r["status"].as_str() != Some("unverifiable")
    }) {
        let Some(url) = row["url"].as_str().map(String::from) else {
            continue;
        };
        let never_indexed = row["index_incomplete"].as_bool().unwrap_or_else(|| {
            row["indexed_sha"].as_str().is_some_and(str::is_empty)
                || row["status"].as_str() == Some("incomplete")
        });
        if never_indexed {
            unfinished.push(url);
        } else {
            resolver.push(url);
        }
    }
    let total = normalized["repo_count"].as_u64().map(|n| n as usize);
    nestweaver_engine::resolver_generation::staleness_note_for(&resolver, total)
        .into_iter()
        .chain(nestweaver_engine::resolver_generation::incomplete_index_note(&unfinished, total))
        .collect()
}

/// Render a `stale_check` tool payload (from either route) and return the
/// exit code: `EXIT_NEEDS_REINDEX` when any repo needs re-indexing.
fn render_stale_check(value: &serde_json::Value, json: bool) -> anyhow::Result<i32> {
    let normalized = normalize_stale_check(value);
    let any_needs_reindex = normalized["any_needs_reindex"].as_bool().unwrap_or(false);
    let repo_count = normalized["repo_count"].as_u64().unwrap_or(0);
    let repos = normalized["repos"].as_array().cloned().unwrap_or_default();

    if json {
        println!("{}", serde_json::to_string_pretty(&normalized)?);
    } else if repos.is_empty() {
        println!("No repos indexed.");
    } else {
        println!(
            "Stale check: {} repo(s), {}",
            repo_count,
            // Gated on the union, not `any_stale`: an `incomplete` repo exits
            // 2, and a banner reading "up to date" above that exit code is
            // the exact dishonesty this contract exists to remove.
            if any_needs_reindex {
                "NEEDS REINDEX"
            } else {
                "up to date"
            }
        );
        for r in &repos {
            println!("{}", stale_check_row_line(r));
        }
    }
    // nw-370: the remedy, on stderr in BOTH modes — the same channel and the
    // same renderer `hubs`/`bridges` use. A `--json` gate reads
    // `resolver_stale_repos`; stdout stays pure JSON either way.
    for note in stale_check_warnings(&normalized) {
        eprintln!("warning: {note}");
    }
    // Stale-check is a freshness gate — exit non-zero when stale.
    //
    // nw-370: generation staleness reuses EXIT_NEEDS_REINDEX (2) rather than
    // taking a fifth code. `2` already means "at least one repo needs
    // re-indexing", the remedy is identical, and `docs/ci-integration.md` plus
    // the shipped pre-push hook already gate on it. Callers that must
    // distinguish the states read `status` / `resolver_stale_repos`.
    Ok(if any_needs_reindex {
        EXIT_NEEDS_REINDEX
    } else {
        EXIT_SUCCESS
    })
}

#[cfg(test)]
mod stale_check_tests {
    use super::*;
    use serde_json::json;

    fn repo(uid: &str, url: &str, sha: &str, root: Option<&str>) -> nestweaver_schema::Repo {
        nestweaver_schema::Repo {
            uid: uid.to_string(),
            url: url.to_string(),
            indexed_sha: sha.to_string(),
            staleness_commits_behind: 0,
            instance_id: "test".to_string(),
            name: None,
            root_path: root.map(str::to_string),
        }
    }

    /// nw-661: the direct route's document IS the tool's, with every row
    /// built by `tool_stale_check` — including repos that share a URL, which
    /// are told apart by uid.
    #[test]
    fn direct_stale_check_document_equals_tool_payload() {
        let store = nestweaver_store::GraphStore::in_memory().expect("in_memory store");
        let gone = tempfile::tempdir().unwrap();
        let gone_path = gone.path().display().to_string();
        let live = tempfile::tempdir().unwrap();
        let live_path = live.path().display().to_string();
        store
            .insert_repo(&repo(
                "repo:gone",
                &format!("file://{gone_path}"),
                "abc",
                Some(&gone_path),
            ))
            .unwrap();
        std::fs::remove_dir_all(gone.path()).unwrap();
        // Two repos sharing one URL (different instances / roots).
        for uid in ["repo:dup-a", "repo:dup-b"] {
            store
                .insert_repo(&repo(
                    uid,
                    "https://example.test/dup",
                    "abc",
                    Some(&live_path),
                ))
                .unwrap();
        }

        let db_path = std::path::Path::new("unused.lbug");
        let document = direct_stale_check_document(&store, db_path).unwrap();
        let tool =
            nestweaver_mcp::tools::dispatch_cli(&store, None, "stale_check", json!({}), None)
                .unwrap();
        assert_eq!(document, tool);

        let rows = document["repos"].as_array().unwrap();
        assert_eq!(document["repo_count"], json!(3), "{document}");
        let by_uid = |uid: &str| rows.iter().find(|r| r["uid"] == uid).unwrap();
        assert_eq!(by_uid("repo:gone")["status"], "missing", "{document}");
        assert_eq!(by_uid("repo:gone")["needs_reindex"], true, "{document}");
        assert_eq!(rows.len(), 3, "{document}");
        assert_eq!(by_uid("repo:dup-a")["url"], by_uid("repo:dup-b")["url"]);
        assert_ne!(by_uid("repo:dup-a")["uid"], by_uid("repo:dup-b")["uid"]);
        assert_eq!(document["any_needs_reindex"], true, "{document}");
    }

    /// nw-991: a file-backed store with one repo and the resolver-generation
    /// sidecar in the given state (`None` leaves the file absent), checked
    /// through the direct route so the sidecar logic is really exercised.
    fn direct_stale_check_with_sidecar(
        sidecar: Option<String>,
        completed: bool,
    ) -> serde_json::Value {
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path().display().to_string();
        let db = dir.path().join("db.lbug");
        let store = nestweaver_store::GraphStore::create(&db).unwrap();
        store
            .insert_repo(&repo(
                "repo:one",
                "https://example.test/one",
                // A non-Git directory can have an empty SHA even after a
                // completed source publication.
                "",
                Some(&root_path),
            ))
            .unwrap();
        if completed {
            store
                .insert_file(&nestweaver_schema::File {
                    uid: "file:one:fixture".to_owned(),
                    path: "fixture.js".to_owned(),
                    repo_uid: "repo:one".to_owned(),
                    content_hash: "fixture".to_owned(),
                })
                .unwrap();
            store
                .set_repo_index_policy("repo:one", "fixture-eligibility")
                .unwrap();
        }
        let sidecar_file = nestweaver_engine::sidecar_path(
            &db,
            nestweaver_engine::resolver_generation::RESOLVER_GENERATION_SIDECAR,
        );
        match sidecar {
            Some(bytes) => std::fs::write(&sidecar_file, bytes).unwrap(),
            None => assert!(
                !sidecar_file.exists(),
                "a fresh store must not write the sidecar"
            ),
        }
        direct_stale_check_document(&store, &db).unwrap()
    }

    fn assert_every_repo_outdated_resolver(document: &serde_json::Value) {
        let rows = document["repos"].as_array().unwrap();
        assert!(!rows.is_empty(), "{document}");
        for row in rows {
            assert_eq!(row["status"], "outdated_resolver", "{document}");
            assert_eq!(row["needs_reindex"], true, "{document}");
            assert_eq!(row["resolver_stale"], true, "{document}");
            assert_eq!(row["index_incomplete"], false, "{document}");
        }
        assert_eq!(document["any_needs_reindex"], true, "{document}");
        assert_eq!(document["incomplete_repos"], json!([]), "{document}");
        assert_eq!(
            document["resolver_stale_repos"],
            json!(["https://example.test/one"]),
            "{document}"
        );
        let warnings = stale_check_warnings(&normalize_stale_check(document));
        assert!(
            warnings
                .iter()
                .any(|note| note.contains("index --repo <path> --force")),
            "{warnings:?}"
        );
    }

    /// nw-991: a MISSING sidecar means every repo predates the record.
    #[test]
    fn direct_stale_check_reports_outdated_resolver_for_a_missing_sidecar() {
        assert_every_repo_outdated_resolver(&direct_stale_check_with_sidecar(None, true));
        let unfinished = direct_stale_check_with_sidecar(None, false);
        assert_eq!(
            unfinished["repos"][0]["status"], "incomplete",
            "{unfinished}"
        );
        assert_eq!(
            unfinished["repos"][0]["index_incomplete"], true,
            "{unfinished}"
        );
        assert_eq!(
            unfinished["incomplete_repos"],
            json!(["https://example.test/one"]),
            "{unfinished}"
        );
        let warnings = stale_check_warnings(&normalize_stale_check(&unfinished));
        assert!(
            warnings
                .iter()
                .any(|note| note.contains("index --repo <path>` to complete it")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().all(|note| !note.contains("--force")),
            "{warnings:?}"
        );
    }

    /// nw-991: an unparsable sidecar reads as an empty record, so every repo
    /// is stale rather than `ok`.
    #[test]
    fn direct_stale_check_reports_outdated_resolver_for_a_corrupt_sidecar() {
        assert_every_repo_outdated_resolver(&direct_stale_check_with_sidecar(
            Some("{malformed".to_string()),
            true,
        ));
    }

    /// nw-991: a generation ABOVE the running resolver is not current either.
    #[test]
    fn direct_stale_check_reports_outdated_resolver_for_a_future_generation_sidecar() {
        let future = nestweaver_engine::resolver_generation::RESOLVER_GENERATION + 1;
        assert_every_repo_outdated_resolver(&direct_stale_check_with_sidecar(
            Some(json!({"repos": {"repo:one": future}}).to_string()),
            true,
        ));
    }

    /// Counterweight for the three tests above: the current generation is not
    /// reported as outdated, so they cannot pass by flagging everything.
    #[test]
    fn direct_stale_check_does_not_flag_a_current_generation_sidecar() {
        let current = nestweaver_engine::resolver_generation::RESOLVER_GENERATION;
        let document = direct_stale_check_with_sidecar(
            Some(json!({"repos": {"repo:one": current}}).to_string()),
            true,
        );
        let row = &document["repos"][0];
        assert_eq!(row["status"], "ok", "{document}");
        assert_eq!(row["resolver_stale"], false, "{document}");
        assert_eq!(row["index_incomplete"], false, "{document}");
        assert_eq!(document["any_needs_reindex"], false, "{document}");
    }

    /// The renderer's normaliser derives the URL lists from the rows, so a
    /// payload's own (possibly contradictory) summaries cannot leak through.
    #[test]
    fn normalized_stale_check_derives_lists_from_rows() {
        let payload = json!({
            "repo_count": 3,
            "any_stale": true,
            "stale_repos": ["https://wrong.example/x"],
            "incomplete_repos": ["https://wrong.example/y"],
            "repos": [
                {"uid": "a", "url": "https://example.test/dup", "is_stale": true,
                 "needs_reindex": true, "resolver_stale": false, "status": "stale"},
                {"uid": "b", "url": "https://example.test/dup", "is_stale": false,
                 "needs_reindex": true, "resolver_stale": true, "status": "missing"},
                {"uid": "c", "url": "https://example.test/unfinished", "is_stale": false,
                 "needs_reindex": true, "resolver_stale": false, "index_incomplete": true,
                 "status": "incomplete"},
            ],
        });
        let normalized = normalize_stale_check(&payload);
        assert_eq!(
            normalized["stale_repos"],
            json!(["https://example.test/dup"])
        );
        assert_eq!(
            normalized["needs_reindex_repos"],
            json!([
                "https://example.test/dup",
                "https://example.test/dup",
                "https://example.test/unfinished"
            ])
        );
        assert_eq!(
            normalized["resolver_stale_repos"],
            json!(["https://example.test/dup"])
        );
        assert_eq!(
            normalized["incomplete_repos"],
            json!(["https://example.test/unfinished"])
        );
        // Older daemons without `any_needs_reindex` fall back to `any_stale`.
        assert_eq!(normalized["any_needs_reindex"], json!(true));
    }

    /// Human row lines, with expectations copied from the pre-nw-661
    /// `stale_check_row_line` (unchanged by that commit).
    #[test]
    fn stale_check_row_line_human_output_is_unchanged() {
        let row =
            |status: &str, stale: bool, head: serde_json::Value, behind: serde_json::Value| {
                json!({
                    "url": "https://example.test/r",
                    "indexed_sha": "abcdef0123456789",
                    "current_head": head,
                    "status": status,
                    "is_stale": stale,
                    "staleness_commits_behind": behind,
                })
            };
        let head = || json!("1234567890abcdef");
        let unavailable = "  (commits behind: unavailable — could not be counted)";
        let base = "https://example.test/r  indexed=abcdef01  HEAD=12345678";
        assert_eq!(
            stale_check_row_line(&row("ok", false, head(), json!(0))),
            format!("  [ok] {base}")
        );
        assert_eq!(
            stale_check_row_line(&row("stale", true, head(), json!(3))),
            format!("  [STALE] {base}  (3 commits behind)")
        );
        assert_eq!(
            stale_check_row_line(&row("stale", true, head(), json!(null))),
            format!("  [STALE] {base}{unavailable}")
        );
        assert_eq!(
            stale_check_row_line(&row("missing", true, json!(null), json!(null))),
            format!(
                "  [missing] https://example.test/r  indexed=abcdef01  HEAD=unknown{unavailable}"
            )
        );
        assert_eq!(
            stale_check_row_line(&row("incomplete", false, head(), json!(0))),
            format!("  [incomplete] {base}")
        );
        assert_eq!(
            stale_check_row_line(&row("no_indexable_content", false, head(), json!(0))),
            format!("  [empty] {base}  (indexed successfully; no eligible source files)")
        );
        assert_eq!(
            stale_check_row_line(&row("outdated_resolver", false, head(), json!(0))),
            format!("  [OLD-RESOLVER] {base}  (edges built by an older resolver — re-index)")
        );
    }

    #[test]
    fn stale_check_unverifiable_checkout_omits_head_and_force_index_advice() {
        let row = json!({
            "url": "https://example.test/r",
            "indexed_sha": "abcdef0123456789",
            "current_head": null,
            "status": "unverifiable",
            "status_reason": "restore the registered checkout",
            "is_stale": false,
            "needs_reindex": true,
            "resolver_stale": true,
            "staleness_commits_behind": null,
        });
        assert_eq!(
            stale_check_row_line(&row),
            "  [unverifiable] https://example.test/r  indexed=abcdef01  (restore the registered checkout)"
        );
        let document = normalize_stale_check(&json!({
            "repos": [row],
            "repo_count": 1,
            "any_stale": false,
            "any_needs_reindex": true,
        }));
        assert_eq!(document["any_needs_reindex"], true);
        assert_eq!(document["stale_repos"], json!([]));
        assert!(stale_check_warnings(&document).is_empty());
    }

    /// nw-1115. An interrupted first index (no indexed commit, or status
    /// `incomplete`) must not be described as a resolver problem or told to
    /// `--force`; a repo with an indexed commit and an old generation keeps
    /// both.
    #[test]
    fn stale_check_warning_separates_an_interrupted_first_index_from_an_old_resolver() {
        let document = |rows: serde_json::Value| {
            normalize_stale_check(
                &json!({"repo_count": 2, "any_needs_reindex": true, "repos": rows}),
            )
        };
        let interrupted = json!({"uid": "a", "url": "https://example.test/a", "indexed_sha": "",
            "status": "incomplete", "is_stale": false, "needs_reindex": true,
            "resolver_stale": true});
        let old_resolver = json!({"uid": "b", "url": "https://example.test/b",
            "indexed_sha": "abcdef0123", "status": "outdated_resolver", "is_stale": false,
            "needs_reindex": true, "resolver_stale": true});

        let only_interrupted = stale_check_warnings(&document(json!([interrupted])));
        let text = only_interrupted.join("\n");
        assert!(!text.contains("incompatible with this resolver"), "{text}");
        assert!(!text.contains("--force"), "{text}");
        assert!(text.contains("incomplete"), "{text}");

        // An interrupted RE-index: the repo has an indexed commit and an old
        // generation, but its status is `incomplete`. Same note, no `--force`,
        // and wording that is true for a repo with a partly searchable graph.
        let interrupted_reindex = json!({"uid": "c", "url": "https://example.test/c",
            "indexed_sha": "abcdef0123", "status": "incomplete", "is_stale": false,
            "needs_reindex": true, "resolver_stale": true});
        let reindex = stale_check_warnings(&document(json!([interrupted_reindex])));
        assert_eq!(reindex.len(), 1, "{reindex:?}");
        assert!(
            reindex[0].contains("indexing did not finish"),
            "{reindex:?}"
        );
        assert!(
            !reindex[0].contains("incompatible with this resolver"),
            "{reindex:?}"
        );
        assert!(!reindex[0].contains("--force"), "{reindex:?}");
        assert!(!reindex[0].contains("first index"), "{reindex:?}");
        assert!(
            !reindex[0].contains("not a resolver problem"),
            "{reindex:?}"
        );
        assert!(
            reindex[0].contains("nestweaver index --repo <path>"),
            "{reindex:?}"
        );

        let only_old = stale_check_warnings(&document(json!([old_resolver])));
        assert_eq!(only_old.len(), 1, "{only_old:?}");
        assert!(
            only_old[0].contains("incompatible with this resolver"),
            "{only_old:?}"
        );
        assert!(only_old[0].contains("--force"), "{only_old:?}");

        let both = stale_check_warnings(&document(json!([interrupted, old_resolver])));
        assert_eq!(both.len(), 2, "{both:?}");
    }

    #[test]
    fn render_stale_check_exit_codes() {
        let ok_row = json!({"uid": "a", "url": "https://example.test/a", "indexed_sha": "abcdef0123",
            "current_head": "abcdef0123", "status": "ok", "is_stale": false,
            "needs_reindex": false, "resolver_stale": false});
        let bad_row = json!({"uid": "a", "url": "https://example.test/a", "indexed_sha": "abcdef0123",
            "current_head": "abcdef0123", "status": "outdated_resolver", "is_stale": false,
            "needs_reindex": true, "resolver_stale": true});
        // (a)
        let a = json!({"repo_count": 1, "any_stale": false, "any_needs_reindex": false,
            "repos": [ok_row]});
        assert_eq!(render_stale_check(&a, true).unwrap(), EXIT_SUCCESS);
        // (b)
        let b = json!({"repo_count": 1, "any_stale": false, "any_needs_reindex": true,
            "repos": [bad_row.clone()]});
        assert_eq!(render_stale_check(&b, true).unwrap(), EXIT_NEEDS_REINDEX);
        // (c)
        let c = json!({"repo_count": 0, "any_stale": false, "any_needs_reindex": false,
            "repos": []});
        assert_eq!(render_stale_check(&c, true).unwrap(), EXIT_SUCCESS);
        assert_eq!(render_stale_check(&c, false).unwrap(), EXIT_SUCCESS);
        // (d) older daemon: no `any_needs_reindex` key
        let d = json!({"repo_count": 1, "any_stale": true, "repos": [ok_row]});
        assert_eq!(render_stale_check(&d, true).unwrap(), EXIT_NEEDS_REINDEX);
        // (e) resolver-stale is the only problem
        let e = json!({"repo_count": 1, "any_stale": false, "any_needs_reindex": true,
            "repos": [bad_row]});
        assert_eq!(render_stale_check(&e, true).unwrap(), EXIT_NEEDS_REINDEX);
    }

    #[test]
    fn normalize_stale_check_document_shape() {
        let payload = json!({
            "repo_count": 2,
            "any_stale": true,
            "stale_repos": ["https://wrong.example/x"],
            "_meta": {"stale_repos": ["https://wrong.example/y"]},
            "repos": [
                {"uid": "a", "url": "https://example.test/dup", "is_stale": true,
                 "needs_reindex": true, "resolver_stale": false, "status": "stale"},
                {"uid": "b", "url": "https://example.test/dup", "is_stale": false,
                 "needs_reindex": true, "resolver_stale": true, "status": "missing"},
            ],
        });
        let normalized = normalize_stale_check(&payload);
        let mut keys: Vec<&str> = normalized
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut expected = vec![
            "repo_count",
            "any_stale",
            "any_needs_reindex",
            "stale_repos",
            "needs_reindex_repos",
            "resolver_stale_repos",
            "incomplete_repos",
            "repos",
        ];
        expected.sort_unstable();
        assert_eq!(keys, expected);
        assert!(normalized.get("_meta").is_none());

        let empty = normalize_stale_check(&json!({}));
        assert_eq!(empty["repo_count"], json!(0));
        assert_eq!(empty["any_stale"], json!(false));
        assert_eq!(empty["any_needs_reindex"], json!(false));
        for key in [
            "stale_repos",
            "needs_reindex_repos",
            "resolver_stale_repos",
            "incomplete_repos",
        ] {
            assert_eq!(empty[key], json!([]), "{key}");
        }
        assert_eq!(empty["repos"], json!([]));
    }
}

fn report_invalid_utf8(notes: &[String]) {
    if !notes.is_empty() {
        eprintln!(
            "Warning: {} note(s) indexed with UTF-8 replacement characters.",
            notes.len()
        );
        for path in notes {
            eprintln!("  - {path}");
        }
    }
}

/// Render a finished `brain refresh`'s `--json` payload and pick its exit
/// code (nw-196). The text summary is printed by each route as before.
///
/// `--fail-on-skip` mirrors `index --fail-on-skip` (exit 1), except that a row
/// that is not a coverage loss (`.brainignore`, symlink, default-pruned
/// directory, configured exclude) never fails the run: the engine's
/// `skip_degrades_coverage` predicate decides it (nw-959), the same one the
/// summary, MCP and daemon use. `excluded_by_request` keeps its own meaning.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_vault_refresh(
    json: bool,
    fail_on_skip: bool,
    vault_name: &str,
    incremental: bool,
    message: &str,
    skipped: &[RefreshSkipRow],
    frontmatter_unparsed: &[RefreshSkipRow],
    (utf8_quality_complete, invalid_utf8): (Option<bool>, &[String]),
) -> anyhow::Result<(i32, Option<String>)> {
    let unrequested = skipped.iter().filter(|row| row.degrades_coverage).count();
    let excluded_by_request = skipped.iter().filter(|row| row.excluded_by_request).count();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "vault": vault_name,
                "mode": if incremental { "since" } else { "full" },
                "coverage_status": if unrequested > 0 { "degraded" } else { "complete" },
                "skipped_count": skipped.len(),
                "excluded_by_request_count": excluded_by_request,
                "skipped_files": skipped.iter().map(|row| row.to_json(true)).collect::<Vec<_>>(),
                "frontmatter_unparsed": frontmatter_unparsed
                    .iter()
                    .map(|row| row.to_json(false))
                    .collect::<Vec<_>>(),
                "invalid_utf8_notes": invalid_utf8,
                "utf8_quality_complete": utf8_quality_complete,
                "message": message,
            }))?
        );
    }
    Ok((
        if fail_on_skip && unrequested > 0 {
            EXIT_ERROR
        } else {
            EXIT_SUCCESS
        },
        None,
    ))
}

#[cfg(test)]
mod refresh_coverage_tests {
    use super::{EXIT_ERROR, EXIT_SUCCESS, RefreshSkipRow, finish_vault_refresh};
    use nestweaver_engine::index_md::{SkipReasonCode, SkippedFile};

    fn engine_row(code: SkipReasonCode, reason: &str) -> RefreshSkipRow {
        RefreshSkipRow::from_engine(&SkippedFile::new("p", code, reason))
    }

    fn wire_row(code: &str, detail: &str) -> RefreshSkipRow {
        RefreshSkipRow::from_wire(&nestweaver_proto::IndexSkipDetail {
            path: "p".to_string(),
            reason_code: code.to_string(),
            detail: detail.to_string(),
            ..Default::default()
        })
    }

    /// `(json status line is not printed here)`: the exit code and the row
    /// flags are what `coverage_status` and `--fail-on-skip` derive from.
    fn exit_for(rows: &[RefreshSkipRow]) -> (i32, bool) {
        let degraded = rows.iter().any(|row| row.degrades_coverage);
        let (code, _) =
            finish_vault_refresh(false, true, "v", false, "m", rows, &[], (None, &[])).unwrap();
        (code, degraded)
    }

    const SYMLINK: &str =
        "symlink to a directory is not followed, so nothing through it is indexed";
    const IGNORE_FILE: &str = "ignore file `.gitignore` could not be applied (bad glob)";

    #[test]
    fn symlink_only_skips_are_complete_and_pass_fail_on_skip() {
        for rows in [
            vec![engine_row(SkipReasonCode::Unsupported, SYMLINK)],
            vec![wire_row("unsupported", SYMLINK)],
        ] {
            assert_eq!(exit_for(&rows), (EXIT_SUCCESS, false));
            assert!(!rows[0].excluded_by_request);
        }
    }

    #[test]
    fn oversized_row_degrades_and_fails_on_skip() {
        for rows in [
            vec![
                engine_row(SkipReasonCode::Unsupported, SYMLINK),
                engine_row(SkipReasonCode::Oversized, "too large"),
            ],
            vec![wire_row("oversized", "too large")],
        ] {
            assert_eq!(exit_for(&rows), (EXIT_ERROR, true));
        }
    }

    #[test]
    fn ignore_file_not_applied_row_degrades() {
        for row in [
            engine_row(SkipReasonCode::Ignored, IGNORE_FILE),
            wire_row("ignored", IGNORE_FILE),
        ] {
            assert_eq!(exit_for(&[row]), (EXIT_ERROR, true));
        }
    }

    #[test]
    fn wire_row_with_a_missing_or_unknown_code_degrades() {
        // An older or newer peer's row never reads cleaner than it is.
        for code in ["", "not-a-code"] {
            assert_eq!(exit_for(&[wire_row(code, SYMLINK)]), (EXIT_ERROR, true));
        }
    }

    #[test]
    fn brainignore_row_keeps_excluded_by_request_and_stays_complete() {
        let row = engine_row(
            SkipReasonCode::Ignored,
            nestweaver_engine::index_md::BRAINIGNORE_SKIP_REASON,
        );
        assert!(row.excluded_by_request);
        assert_eq!(exit_for(&[row]), (EXIT_SUCCESS, false));
    }
}

/// 12.1.1 review: the daemon's manifest-recovery state (D3) and its last
/// watcher failure (V1) were in `--json` only. Text shows them too: the
/// recovery state when it is not `ready`, with its error and when it is
/// retried, and the last watcher failure with its kind, age and full error.
/// Both are absent (`null`) off the daemon, and then print nothing.
pub(crate) fn daemon_runtime_status_lines(status: &serde_json::Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(recovery) = status
        .get("manifest_recovery")
        .filter(|recovery| recovery.is_object())
    {
        let state = recovery
            .get("state")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        if state != "ready" {
            let mut line = format!("Manifest recovery: {state}");
            if let Some(attempts) = recovery
                .get("attempts")
                .and_then(|v| v.as_u64())
                .filter(|n| *n > 0)
            {
                line.push_str(&format!(", attempt {attempts}"));
            }
            if let Some(retry) = recovery.get("retry_after_seconds").and_then(|v| v.as_u64()) {
                line.push_str(&format!(", retried in {retry}s"));
            }
            if let Some(error) = recovery.get("error").and_then(|v| v.as_str()) {
                line.push_str(&format!(" -- {error}"));
            }
            lines.push(line);
        }
    }
    if let Some(failure) = status
        .get("last_watcher_failure")
        .filter(|failure| failure.is_object())
    {
        let kind = failure
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let error = failure
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("no detail");
        let age = failure
            .get("at_unix_seconds")
            .and_then(|v| v.as_u64())
            .and_then(|at| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_secs();
                Some(format!(" {}s ago", now.saturating_sub(at)))
            })
            .unwrap_or_default();
        lines.push(format!(
            "Last watcher failure ({kind} watcher,{age}): {error}"
        ));
    }
    lines
}

/// nw-694: `brain status` text says a vault is BLOCKED. The count lived only
/// in `--json` (`vault_derivation`), so a human saw a healthy status while
/// every link-graph tool refused that vault.
///
/// A derivation the daemon is running now is said too, with its vault, phase
/// and how long it has run, so status explains why link-graph tools wait.
pub(crate) fn vault_derivation_status_lines(status: &serde_json::Value) -> Vec<String> {
    let derivation = status.get("vault_derivation");
    let mut lines = Vec::new();
    if let Some(foreign) = derivation.and_then(|derivation| derivation.get("foreign_records")) {
        let instance = foreign
            .get("daemon_instance")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        lines.push(format!(
            "Vault derivation DEGRADED: the Markdown link records belong to a different \
             instance than the running daemon's ({instance}), so link-graph tools refuse every \
             vault. If the daemon was started with a --config whose instance_id differs from \
             this database's, run `nestweaver daemon stop`, then `nestweaver daemon start \
             --reset` (or --config naming the matching instance)."
        ));
    }
    if let Some(running) = derivation
        .and_then(|derivation| derivation.get("in_progress"))
        .filter(|running| running.is_object())
    {
        let text = |key: &str| running.get(key).and_then(|v| v.as_str()).unwrap_or("?");
        let mut detail = format!("phase: {}", text("phase"));
        if let Some(notes) = running.get("indexed_notes").and_then(|v| v.as_u64()) {
            detail.push_str(&format!(", {notes} note(s) indexed"));
        }
        if let Some(elapsed) = running.get("elapsed_seconds").and_then(|v| v.as_u64()) {
            detail.push_str(&format!(", running {elapsed}s"));
        }
        lines.push(format!(
            "Vault derivation in progress: {} ({detail}) -- link-graph tools refuse this vault \
             until it finishes",
            text("root_path")
        ));
    }
    let initial_add = derivation
        .and_then(|derivation| derivation.get("initial_add_required"))
        .and_then(serde_json::Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    for vault in initial_add {
        if let Some(root) = vault.get("root_path").and_then(serde_json::Value::as_str) {
            lines.push(format!(
                "Vault add still pending: {root}. To retry, run nestweaver brain add {}.",
                nestweaver_engine::shell_quote(root)
            ));
        }
    }
    let Some(blocked) = derivation
        .and_then(|derivation| derivation.get("blocked_vaults"))
        .and_then(|blocked| blocked.as_array())
    else {
        return lines;
    };
    lines.extend(blocked.iter().filter(|vault| {
        !initial_add.iter().any(|pending| pending["vault_uid"] == vault["vault_uid"])
    }).map(|vault| {
        let root = vault
            .get("root_path")
            .and_then(|v| v.as_str())
            .unwrap_or("<unknown vault>");
        let reason = vault
            .get("reason")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        format!(
            "Vault BLOCKED: {root} ({reason}) -- Markdown link derivation is not current, so \
                 link-graph tools refuse it. Fix the unreadable path and run a full \
                 `nestweaver brain refresh {root}`."
        )
    }));
    lines
}

#[cfg(test)]
mod vault_derivation_status_tests {
    use super::{daemon_runtime_status_lines, vault_derivation_status_lines};

    #[test]
    fn an_unregistered_pending_vault_recommends_add_without_refresh() {
        let status = serde_json::json!({"vault_derivation": {
            "initial_add_required": [{"vault_uid":"pending","root_path":"/tmp/my vault"}],
            "blocked_vaults": [
                {"vault_uid":"pending","root_path":"/tmp/my vault"},
                {"vault_uid":"registered","root_path":"/tmp/known"}
            ],
        }});
        let lines = vault_derivation_status_lines(&status);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("brain add '/tmp/my vault'"), "{lines:?}");
        assert!(lines[1].contains("brain refresh /tmp/known"), "{lines:?}");
    }

    /// 12.1.1 review: manifest recovery and the last watcher failure reach
    /// the text output, not only `--json`.
    #[test]
    fn brain_status_text_shows_manifest_recovery_and_the_last_watcher_failure() {
        let status = serde_json::json!({
            "manifest_recovery": {
                "state": "deferred",
                "attempts": 2,
                "retry_after_seconds": 30,
                "error": "deferred: contention: the manifest capture of repo:a exceeded its 60s budget",
            },
            "last_watcher_failure": {
                "kind": "vault",
                "at_unix_seconds": 1,
                "error": "watched vault refresh (per-note transactions): Cannot start a new write transaction",
            },
        });
        let lines = daemon_runtime_status_lines(&status);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("Manifest recovery: deferred, attempt 2, retried in 30s"));
        assert!(lines[0].contains("contention"), "{}", lines[0]);
        assert!(lines[1].starts_with("Last watcher failure (vault watcher, "));
        assert!(lines[1].contains("Cannot start a new write transaction"));

        // Ready and absent (null off the daemon) print nothing.
        let quiet = serde_json::json!({
            "manifest_recovery": { "state": "ready", "attempts": 0 },
            "last_watcher_failure": null,
        });
        assert!(daemon_runtime_status_lines(&quiet).is_empty());
        assert!(daemon_runtime_status_lines(&serde_json::json!({})).is_empty());
    }

    /// nw-694: a Blocked vault is said in the text render.
    #[test]
    fn a_blocked_vault_gets_a_status_line_naming_it() {
        let status = serde_json::json!({
            "vault_derivation": {
                "pending_or_blocked_vaults": 1,
                "blocked_vaults": [
                    { "root_path": "/v/brain", "reason": "publication_incomplete" }
                ]
            }
        });
        let lines = vault_derivation_status_lines(&status);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("Vault BLOCKED: /v/brain"), "{}", lines[0]);
        assert!(lines[0].contains("brain refresh /v/brain"), "{}", lines[0]);
    }

    /// A derivation running now is said with its vault, phase and progress.
    #[test]
    fn a_running_derivation_gets_a_status_line_naming_it() {
        let status = serde_json::json!({
            "vault_derivation": {
                "pending_or_blocked_vaults": 1,
                "blocked_vaults": [],
                "in_progress": {
                    "vault_uid": "vlt:default:abc",
                    "root_path": "/v/brain",
                    "phase": "refreshing notes",
                    "indexed_notes": 4000,
                    "elapsed_seconds": 12
                }
            }
        });
        let lines = vault_derivation_status_lines(&status);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("Vault derivation in progress: /v/brain"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("phase: refreshing notes"), "{}", lines[0]);
        assert!(lines[0].contains("4000 note(s)"), "{}", lines[0]);
        assert!(lines[0].contains("running 12s"), "{}", lines[0]);
    }

    /// QA: records stamped under another instance (a daemon autostarted by a
    /// one-off `--config` naming a different instance_id) made every
    /// link-graph read fail with ForeignRecord while status showed nothing.
    #[test]
    fn foreign_records_get_a_degraded_line_naming_the_fix() {
        let status = serde_json::json!({
            "vault_derivation": {
                "foreign_records": { "daemon_instance": "other", "instance_stated_by_config": true }
            }
        });
        let lines = vault_derivation_status_lines(&status);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("DEGRADED"), "{}", lines[0]);
        assert!(lines[0].contains("(other)"), "{}", lines[0]);
        assert!(lines[0].contains("daemon start --reset"), "{}", lines[0]);
    }

    /// Counterweight: no Blocked vault, no line.
    #[test]
    fn no_blocked_vault_means_no_line() {
        let status = serde_json::json!({
            "vault_derivation": {
                "pending_or_blocked_vaults": 0,
                "blocked_vaults": [],
                "in_progress": null
            }
        });
        assert!(vault_derivation_status_lines(&status).is_empty());
        assert!(vault_derivation_status_lines(&serde_json::json!({})).is_empty());
    }
}

/// nw-511. `brain context`'s not-found report, shared by the daemon and
/// direct routes. The engine's message is the useful part: it says the
/// command resolves a NAME and gives the `nestweaver investigate '<query>'`
/// command to run for a natural-language question. Both `--json` envelopes
/// used to drop it, and the daemon's text route printed the RPC wrapper's
/// top line. Now both routes report the ROOT cause, in `message` on stdout
/// under `--json` (the same key `context` uses) and as the text on stderr.
pub(crate) fn report_brain_context_not_found(
    error: &anyhow::Error,
    json: bool,
    seeds: &[String],
) -> anyhow::Result<i32> {
    // nw-113: a qualified seed that named nothing carries the same
    // `path::name` suggestions `impact` gives.
    let candidates = envelope_did_you_mean(error);
    report_brain_context_not_found_with(error, json, seeds, &candidates)
}

/// nw-969: an `Ok` payload with `status: "not_found"` as the error the
/// not-found report takes, or `None` for any other payload.
pub(crate) fn brain_context_not_found_from_payload(
    payload: &serde_json::Value,
) -> Option<anyhow::Error> {
    if payload.get("status").and_then(|v| v.as_str()) != Some("not_found") {
        return None;
    }
    let message = payload
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("No seeds resolved.");
    Some(anyhow::anyhow!(message.to_string()))
}

fn report_brain_context_not_found_with(
    error: &anyhow::Error,
    json: bool,
    seeds: &[String],
    candidates: &[String],
) -> anyhow::Result<i32> {
    let message = brain_context_not_found_message(error);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&brain_context_not_found_payload(
                &message, seeds, candidates
            ))?
        );
    } else {
        eprintln!("{message}");
        eprint_did_you_mean(candidates);
    }
    Ok(EXIT_NOT_FOUND)
}

/// The engine's "No seeds resolved." sentence from anywhere in the chain,
/// without the transport's wrapper around it.
pub(crate) fn brain_context_not_found_message(error: &anyhow::Error) -> String {
    let rendered: Vec<String> = error.chain().map(ToString::to_string).collect();
    rendered
        .iter()
        .find_map(|cause| {
            cause
                .find("No seeds resolved.")
                .map(|start| cause[start..].to_string())
        })
        .unwrap_or_else(|| format!("{error:#}"))
}

pub(crate) fn brain_context_not_found_payload(
    message: &str,
    seeds: &[String],
    did_you_mean: &[String],
) -> serde_json::Value {
    nestweaver_schema::responses::with_did_you_mean(
        serde_json::json!({
            "error": "not found",
            "status": "not_found",
            "message": message,
            "seeds_expanded": 0,
            "connected": [],
            "unresolved_seeds": seeds,
        }),
        did_you_mean,
    )
}

/// A seed naming a vault with no notes (or a repo with no symbols) is not a
/// miss: exit 1 (a valid request the graph cannot answer yet), not 2, with
/// `status: "empty"` under `--json` rather than the not-found envelope.
pub(crate) fn report_brain_context_empty(
    error: &anyhow::Error,
    json: bool,
    seeds: &[String],
) -> anyhow::Result<i32> {
    let message = error
        .chain()
        .map(ToString::to_string)
        .find_map(|cause| {
            cause
                .find(nestweaver_engine::query::EMPTY_SEED_CONTAINER)
                .map(|start| cause[start..].to_string())
        })
        .unwrap_or_else(|| format!("{error:#}"));
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&brain_context_empty_payload(&message, seeds))?
        );
    } else {
        eprintln!("{message}");
    }
    Ok(EXIT_ERROR)
}

pub(crate) fn brain_context_empty_payload(message: &str, seeds: &[String]) -> serde_json::Value {
    serde_json::json!({
        "error": "seed container is empty",
        "status": "empty",
        "message": message,
        "seeds_expanded": 0,
        "connected": [],
        "empty_seeds": seeds,
    })
}

#[cfg(test)]
mod brain_context_not_found_tests {
    use super::*;

    const ENGINE: &str = "No seeds resolved. Tried as UIDs, note titles, tags (with or without '#'), symbol names. This command resolves a NAME (UID, note title, tag, or symbol name) — for a natural-language question, run `nestweaver investigate 'how does auth work'` instead, which falls back to full-text search. Unresolved: [\"how does auth work\"]";

    /// nw-511: the `--json` envelope carries the engine's investigate hint,
    /// and a daemon wrapper around it is stripped (the text route used to
    /// print only the wrapper's top line).
    #[test]
    fn the_not_found_envelope_carries_the_investigate_hint() {
        let seeds = vec!["how does auth work".to_string()];
        let wrapped = anyhow::anyhow!("tool brain_context failed: {ENGINE}")
            .context("brain_context RPC failed");
        let message = brain_context_not_found_message(&wrapped);
        assert_eq!(message, ENGINE);
        let payload = brain_context_not_found_payload(&message, &seeds, &[]);
        assert!(
            payload["message"]
                .as_str()
                .unwrap()
                .contains("nestweaver investigate 'how does auth work'"),
            "{payload}"
        );
        assert_eq!(payload["status"], "not_found");
        assert_eq!(payload["error"], "not found");
        assert_eq!(payload["unresolved_seeds"], serde_json::json!(seeds));
    }

    /// An empty vault is not a miss: its own status, and the engine's text
    /// without the transport wrapper.
    #[test]
    fn an_empty_vault_seed_has_its_own_envelope() {
        let engine = format!(
            "{} vault vlt:x has no notes, so there is nothing to seed from.",
            nestweaver_engine::query::EMPTY_SEED_CONTAINER
        );
        let payload = brain_context_empty_payload(&engine, &["vlt:x".to_string()]);
        assert_eq!(payload["status"], "empty");
        assert_ne!(payload["error"], "not found");
        assert_eq!(payload["empty_seeds"], serde_json::json!(["vlt:x"]));
    }

    /// nw-969: a hybrid `Ok` not-found payload is reported, not decoded as a
    /// `BrainContextResult` (which fails with `missing field connected`).
    #[test]
    fn a_not_found_payload_is_reported_not_decoded() {
        let payload = serde_json::json!({
            "status": "not_found",
            "message": ENGINE,
            "_meta": {"sources": ["local"]},
        });
        let error = brain_context_not_found_from_payload(&payload).expect("not_found payload");
        let message = brain_context_not_found_message(&error);
        assert!(message.contains("nestweaver investigate"), "{message}");
        assert!(!message.contains("missing field"), "{message}");
        let seeds = vec!["how does auth work".to_string()];
        assert_eq!(
            report_brain_context_not_found_with(&error, true, &seeds, &[]).unwrap(),
            EXIT_NOT_FOUND
        );
        // COUNTERWEIGHT: a real result is not a miss.
        assert!(
            brain_context_not_found_from_payload(&serde_json::json!({"connected": []})).is_none()
        );
    }

    /// COUNTERWEIGHT: the direct route's bare engine error is used as is.
    #[test]
    fn a_bare_engine_error_is_reported_verbatim() {
        assert_eq!(
            brain_context_not_found_message(&anyhow::anyhow!(ENGINE)),
            ENGINE
        );
    }
}

/// Text rendering of the `broken-links` payload, for both routes.
///
/// Population counts come from the envelope: the page is a sample of the
/// population and cannot answer "does this vault have broken links".
fn render_broken_links_payload(value: &serde_json::Value, offset: usize) -> anyhow::Result<()> {
    let count = |key: &str| value.get(key).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let links: Vec<nestweaver_engine::BrokenLink> = value
        .get("broken_links")
        .map(|rows| serde_json::from_value(rows.clone()))
        .transpose()?
        .unwrap_or_default();
    let low: Vec<nestweaver_engine::BrokenLink> = value
        .get("low_confidence")
        .filter(|rows| rows.is_array())
        .map(|rows| serde_json::from_value(rows.clone()))
        .transpose()?
        .unwrap_or_default();
    let total = count("total");
    let low_total = count("low_confidence_total");
    if links.is_empty() {
        println!("No broken or ambiguous wikilinks found.");
    } else {
        let range = if offset > 0 {
            format!("{} of {total}, from offset {offset}", links.len())
        } else {
            format!("{} of {total}", links.len())
        };
        println!("Broken / ambiguous wikilinks ({range}):");
    }
    print_link_classification(count("unresolved"), count("ambiguous"), low_total);
    for l in &links {
        println!(
            "  [[{}]] in {} (confidence {:.2}) — {}",
            l.wikilink_text,
            l.source_path,
            l.confidence,
            describe_link_resolution(l)
        );
        if !l.suggested_target_uids.is_empty() {
            print_link_suggestions(l);
        }
    }
    if !low.is_empty() {
        println!(
            "Low-confidence wikilinks — resolved, not broken ({} of {low_total}):",
            low.len()
        );
        for l in &low {
            println!(
                "  [[{}]] in {} (confidence {:.2}) — {}",
                l.wikilink_text,
                l.source_path,
                l.confidence,
                describe_link_resolution(l)
            );
        }
    }
    Ok(())
}

/// Separate compatibility causes from Git HEAD freshness in human status too.
///
/// `observation` is the daemon's `status_observation` object when the status
/// came from a cached observation. The block is computed when that
/// observation was captured, so while it is stale the lines are labelled as
/// of that observation instead of reading as current instructions (nw-1124).
fn print_index_compatibility(value: &serde_json::Value, observation: Option<&serde_json::Value>) {
    for line in render_index_compatibility(value, observation) {
        println!("{line}");
    }
}

fn compatibility_row_text(row: &serde_json::Value) -> String {
    match row {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Object(object) => {
            let identity = ["vault_uid", "repo_uid"]
                .iter()
                .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str));
            let detail = object
                .get("url")
                .and_then(serde_json::Value::as_str)
                .filter(|url| !url.is_empty());
            let remedy = object.get("remedy").and_then(serde_json::Value::as_str);
            let Some(identity) = identity else {
                return row.to_string();
            };
            let mut text = identity.to_string();
            if let Some(detail) = detail {
                text.push_str(&format!(" ({detail})"));
            }
            if let Some(remedy) = remedy {
                text.push_str(&format!(": {remedy}"));
            }
            if let Some(hint) = object.get("hint").and_then(serde_json::Value::as_str) {
                text.push_str(&format!(" ({hint})"));
            }
            text
        }
        other => other.to_string(),
    }
}

/// A vault row the daemon marked as being re-derived by itself, with the
/// progress it knows (nw-1066).
fn re_deriving_row_text(row: &serde_json::Value) -> String {
    let uid = row
        .get("vault_uid")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("(unnamed)");
    let mut detail = vec!["re-deriving".to_string()];
    if let Some(phase) = row.get("phase").and_then(serde_json::Value::as_str) {
        detail.push(format!("phase {phase}"));
    }
    if let Some(notes) = row.get("indexed_notes").and_then(serde_json::Value::as_u64) {
        detail.push(format!("{notes} notes indexed"));
    }
    if let Some(seconds) = row
        .get("elapsed_seconds")
        .and_then(serde_json::Value::as_u64)
    {
        detail.push(format!("{seconds}s elapsed"));
    }
    format!(
        "{uid}: {}; the daemon is doing this itself and it clears by itself",
        detail.join(", ")
    )
}

fn render_index_compatibility(
    value: &serde_json::Value,
    observation: Option<&serde_json::Value>,
) -> Vec<String> {
    let is_re_deriving = |row: &serde_json::Value| {
        row.get("re_deriving").and_then(serde_json::Value::as_bool) == Some(true)
    };
    let mut lines = Vec::new();
    for (key, label) in [
        (
            "resolver_incompatible_repos",
            "Resolver incompatible repositories",
        ),
        ("incomplete_repos", "Incomplete repository publications"),
        ("vault_refresh_required", "Vaults requiring a full refresh"),
    ] {
        let Some(rows) = value.get(key).and_then(serde_json::Value::as_array) else {
            continue;
        };
        if key == "vault_refresh_required" {
            let active: Vec<_> = rows.iter().filter(|row| is_re_deriving(row)).collect();
            if !active.is_empty() {
                lines.push(format!(
                    "  Vaults re-deriving after an upgrade: {}",
                    active.len()
                ));
                lines.extend(
                    active
                        .iter()
                        .map(|row| format!("    {}", re_deriving_row_text(row))),
                );
            }
        }
        let actionable: Vec<_> = rows
            .iter()
            .filter(|row| key != "vault_refresh_required" || !is_re_deriving(row))
            .collect();
        if !actionable.is_empty() {
            lines.push(format!("  {label}: {}", actionable.len()));
            lines.extend(
                actionable
                    .iter()
                    .map(|row| format!("    {}", compatibility_row_text(row))),
            );
        }
    }
    if !lines.is_empty()
        && let Some(observation) = observation
        && observation
            .get("stale")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        lines.insert(
            0,
            format!(
                "  As of generation {} (stale observation may be out of date; re-run in a few seconds):",
                observation
                    .get("as_of_generation")
                    .map_or_else(|| "?".to_string(), ToString::to_string)
            ),
        );
    }
    lines
}

#[cfg(test)]
mod index_compatibility_render_tests {
    use super::render_index_compatibility;
    use serde_json::json;

    fn compat() -> serde_json::Value {
        json!({
            "resolver_incompatible_repos": ["repo:a"],
            "incomplete_repos": [],
            "vault_refresh_required": [
                {"vault_uid": "vlt:stale", "remedy": "Run a full brain refresh for this vault under its matching configuration"}
            ]
        })
    }

    #[test]
    fn rows_print_as_text_not_json() {
        let text = render_index_compatibility(&compat(), None).join("\n");
        assert!(
            text.contains("Vaults requiring a full refresh: 1"),
            "{text}"
        );
        assert!(
            text.contains("vlt:stale: Run a full brain refresh"),
            "{text}"
        );
        assert!(!text.contains("{\""), "no raw JSON object: {text}");
        assert!(
            !text.contains("\"repo:a\""),
            "no quoted JSON string: {text}"
        );
        assert!(text.contains("    repo:a"), "{text}");
    }

    #[test]
    fn a_vault_the_daemon_is_re_deriving_is_not_a_refresh_instruction() {
        let mut value = compat();
        value["vault_refresh_required"] = json!([
            {"vault_uid": "vlt:active", "re_deriving": true, "phase": "recording",
             "indexed_notes": 12, "elapsed_seconds": 7, "remedy": "x"},
            {"vault_uid": "vlt:blocked", "remedy": "Run a full brain refresh for this vault under its matching configuration"}
        ]);
        let text = render_index_compatibility(&value, None).join("\n");
        assert!(
            text.contains("vlt:active: re-deriving, phase recording, 12 notes indexed, 7s elapsed"),
            "{text}"
        );
        assert!(
            text.contains("Vaults requiring a full refresh: 1"),
            "{text}"
        );
        assert!(
            text.contains("vlt:blocked: Run a full brain refresh"),
            "{text}"
        );
        assert!(!text.contains("{\"remedy\""), "{text}");

        let mut only_active = compat();
        only_active["resolver_incompatible_repos"] = json!([]);
        only_active["vault_refresh_required"] = json!([
            {"vault_uid": "vlt:active", "re_deriving": true, "phase": "recording"}
        ]);
        let text = render_index_compatibility(&only_active, None).join("\n");
        assert!(!text.contains("Vaults requiring a full refresh"), "{text}");
        assert!(!text.contains("{\"remedy\""), "{text}");
        assert!(text.contains("re-deriving"), "{text}");
    }

    #[test]
    fn an_unknown_row_shape_falls_back_to_its_compact_json() {
        let mut value = compat();
        value["vault_refresh_required"] = json!([{"surprise": "shape", "n": 3}]);
        let text = render_index_compatibility(&value, None).join("\n");
        assert!(text.contains(r#"{"n":3,"surprise":"shape"}"#), "{text}");
        assert!(!text.contains("(unnamed)"), "{text}");
    }

    #[test]
    fn a_queued_vault_keeps_its_row_with_the_hint() {
        let mut value = compat();
        value["vault_refresh_required"] = json!([
            {"vault_uid": "vlt:queued", "queued": true, "remedy": "Run a full brain refresh",
             "hint": "the daemon normally re-derives this after an upgrade; if it does not clear, run a full refresh"}
        ]);
        let text = render_index_compatibility(&value, None).join("\n");
        assert!(
            text.contains("Vaults requiring a full refresh: 1"),
            "{text}"
        );
        assert!(
            text.contains("vlt:queued: Run a full brain refresh (the daemon normally re-derives this after an upgrade; if it does not clear, run a full refresh)"),
            "{text}"
        );
    }

    #[test]
    fn a_stale_observation_labels_the_block_and_a_completed_one_does_not() {
        let stale = json!({"stale": true, "as_of_generation": 8});
        let lines = render_index_compatibility(&compat(), Some(&stale));
        assert!(
            lines[0].starts_with("  As of generation 8 (stale observation"),
            "marker precedes the block: {lines:?}"
        );
        assert!(
            lines[0].contains("observation may be out of date; re-run in a few seconds"),
            "{lines:?}"
        );
        assert!(!lines[0].contains("refresh in progress"), "{lines:?}");

        let fresh = json!({"stale": false, "as_of_generation": 15});
        let text = render_index_compatibility(&compat(), Some(&fresh)).join("\n");
        assert!(!text.contains("As of generation"), "{text}");
        let text = render_index_compatibility(&compat(), None).join("\n");
        assert!(!text.contains("As of generation"), "{text}");

        let empty = json!({"resolver_incompatible_repos": [], "incomplete_repos": [], "vault_refresh_required": []});
        assert!(render_index_compatibility(&empty, Some(&stale)).is_empty());
    }
}

#[cfg(test)]
mod direct_vault_derivation_tests {
    use super::*;
    use clap::Parser;

    fn invoke(vault: &Path, db: &Path, subcommand: &str, extra: &[&str]) -> anyhow::Result<i32> {
        let mut args = vec![
            std::ffi::OsString::from("nestweaver"),
            "brain".into(),
            subcommand.into(),
            vault.as_os_str().to_owned(),
            "--db".into(),
            db.as_os_str().to_owned(),
        ];
        args.extend(extra.iter().map(|value| std::ffi::OsString::from(*value)));
        // Building the full derived CLI exceeds the default test-thread stack.
        // Keep parsing and the direct command on the same bounded fixture worker,
        // as the existing CLI-tree tests do, without changing process-wide limits.
        let worker = std::thread::Builder::new()
            .name("direct-vault-cli-fixture".into())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || -> anyhow::Result<i32> {
                let cli = Cli::try_parse_from(args)?;
                let Commands::Brain { command } = cli.command else {
                    unreachable!()
                };
                let out = OutputConfig {
                    quiet: true,
                    verbose: false,
                    color: false,
                };
                run_brain(*command, &out, std::time::Instant::now(), false).map(|outcome| outcome.0)
            })?;
        match worker.join() {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn refresh_debt(db: &Path) -> usize {
        let store = GraphStore::open_read_only(db).unwrap();
        nestweaver_mcp::tools::index_compatibility_json(&store, None).unwrap()
            ["vault_refresh_required"].as_array().unwrap().len()
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("vault");
        std::fs::create_dir(&vault).unwrap();
        std::fs::write(vault.join("note.md"), "# Note\n\nFirst body.\n").unwrap();
        let db = dir.path().join("brain.lbug");
        (dir, vault, db)
    }

    #[test]
    fn direct_full_refresh_certifies_and_clean_since_retains_only_prior_current() {
        let (_dir, vault, db) = fixture();
        assert_eq!(invoke(&vault, &db, "add", &[]).unwrap(), EXIT_SUCCESS);
        assert_eq!(refresh_debt(&db), 0);
        std::fs::write(vault.join("note.md"), "# Note\n\nUpdated body.\n").unwrap();
        assert_eq!(
            invoke(&vault, &db, "refresh", &["--since", "1970-01-01T00:00:00Z"]).unwrap(),
            EXIT_SUCCESS
        );
        assert_eq!(
            refresh_debt(&db),
            0,
            "clean incremental retains admitted Current"
        );
        std::fs::remove_file(nestweaver_engine::markdown_derivation::record_path(&db)).unwrap();
        assert_eq!(
            invoke(&vault, &db, "refresh", &["--since", "1970-01-01T00:00:00Z"]).unwrap(),
            EXIT_SUCCESS
        );
        assert_eq!(
            refresh_debt(&db),
            1,
            "incremental coverage cannot mint missing Current"
        );
        assert_eq!(invoke(&vault, &db, "refresh", &[]).unwrap(), EXIT_SUCCESS);
        assert_eq!(refresh_debt(&db), 0);
        {
            use nestweaver_engine::markdown_derivation as derivation;
            let store = GraphStore::open_read_only(&db).unwrap();
            let identity = store.publication_identity().unwrap().unwrap();
            let expected = derivation::expectation(&identity, "default");
            let mut records = derivation::load_records(&db, &expected).unwrap().unwrap();
            for record in records.vaults.values_mut() {
                record.derivation_version = derivation::DERIVATION_VERSION - 1;
                record.witness.as_mut().unwrap().derivation_version = record.derivation_version;
            }
            derivation::save_records(&db, &records, &expected).unwrap();
        }
        assert_eq!(
            invoke(&vault, &db, "refresh", &["--since", "1970-01-01T00:00:00Z"]).unwrap(),
            EXIT_SUCCESS
        );
        assert_eq!(
            refresh_debt(&db),
            1,
            "incremental coverage cannot mint stale Current"
        );
        assert_eq!(invoke(&vault, &db, "refresh", &[]).unwrap(), EXIT_SUCCESS);
        assert_eq!(refresh_debt(&db), 0);
    }

    #[test]
    fn direct_refresh_search_failure_retires_prior_current_witness() {
        let (_dir, vault, db) = fixture();
        assert_eq!(invoke(&vault, &db, "add", &[]).unwrap(), EXIT_SUCCESS);
        assert_eq!(refresh_debt(&db), 0);
        let search = tantivy_sidecar_path_for(&db);
        let saved = search.with_extension("saved-search");
        std::fs::rename(&search, &saved).unwrap();
        std::fs::write(&search, b"not a search directory").unwrap();
        std::fs::write(
            vault.join("note.md"),
            "# Note\n\nNew content before search failure.\n",
        )
        .unwrap();
        let outcome = invoke(&vault, &db, "refresh", &[]);
        if let Err(error) = outcome {
            let reason = format!("{error:#}").to_lowercase();
            assert!(
                reason.contains("search") || reason.contains("tantivy"),
                "{reason}"
            );
        }
        assert!(
            search.is_file(),
            "the search-directory fault must remain present"
        );
        assert_eq!(
            refresh_debt(&db),
            1,
            "failed search must not retain old Current proof"
        );
        std::fs::remove_file(&search).unwrap();
        std::fs::rename(&saved, &search).unwrap();
        assert_eq!(invoke(&vault, &db, "refresh", &[]).unwrap(), EXIT_SUCCESS);
        assert_eq!(refresh_debt(&db), 0);
    }

    #[test]
    fn direct_refresh_refuses_corrupt_derivation_before_changing_graph() {
        let (_dir, vault, db) = fixture();
        assert_eq!(invoke(&vault, &db, "add", &[]).unwrap(), EXIT_SUCCESS);
        let note_hash = {
            let store = GraphStore::open_read_only(&db).unwrap();
            store.list_notes(None).unwrap()[0].content_hash.clone()
        };
        let sidecar = nestweaver_engine::markdown_derivation::record_path(&db);
        std::fs::write(&sidecar, b"corrupt proof").unwrap();
        std::fs::write(vault.join("note.md"), "# Note\n\nMust not commit.\n").unwrap();
        assert!(invoke(&vault, &db, "refresh", &[]).is_err());
        assert_eq!(std::fs::read(&sidecar).unwrap(), b"corrupt proof");
        let store = GraphStore::open_read_only(&db).unwrap();
        assert_eq!(store.list_notes(None).unwrap()[0].content_hash, note_hash);
    }

    #[test]
    fn direct_refresh_preserves_a_valid_foreign_physical_derivation_record() {
        let (_dir, vault, db) = fixture();
        let (_foreign_dir, foreign_vault, foreign_db) = fixture();
        assert_eq!(invoke(&vault, &db, "add", &[]).unwrap(), EXIT_SUCCESS);
        assert_eq!(
            invoke(&foreign_vault, &foreign_db, "add", &[]).unwrap(),
            EXIT_SUCCESS
        );
        let note_hash = {
            let store = GraphStore::open_read_only(&db).unwrap();
            store.list_notes(None).unwrap()[0].content_hash.clone()
        };
        let foreign = std::fs::read(nestweaver_engine::markdown_derivation::record_path(
            &foreign_db,
        ))
        .unwrap();
        let sidecar = nestweaver_engine::markdown_derivation::record_path(&db);
        std::fs::write(&sidecar, &foreign).unwrap();
        std::fs::write(
            vault.join("note.md"),
            "# Note\n\nMust not replace foreign proof.\n",
        )
        .unwrap();
        assert!(invoke(&vault, &db, "refresh", &[]).is_err());
        assert_eq!(std::fs::read(&sidecar).unwrap(), foreign);
        let store = GraphStore::open_read_only(&db).unwrap();
        assert_eq!(store.list_notes(None).unwrap()[0].content_hash, note_hash);
    }
}

/// Append one structured warning to a `brain status` document's `warnings`
/// array, creating the array when it is absent. The daemon's own warnings
/// (`{kind, warning, ...}` objects) are kept in order (nw-7b1h).
fn push_status_warning(value: &mut serde_json::Value, warning: serde_json::Value) {
    match value.get_mut("warnings") {
        Some(serde_json::Value::Array(warnings)) => warnings.push(warning),
        _ => value["warnings"] = serde_json::json!([warning]),
    }
}

/// The `brain status` warning for a persisted daemon config that no longer
/// validates (nw-7b1h). The first line of the error names the file and the
/// cause; its last non-empty line is the reset command.
fn persisted_config_unusable_warning(error: &anyhow::Error) -> serde_json::Value {
    let detail = format!("{error:#}");
    let first_line = detail.lines().next().unwrap_or("no detail").trim();
    let action = detail
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .filter(|line| line.starts_with("nestweaver "))
        .unwrap_or("fix the config file named above");
    serde_json::json!({
        "kind": "persisted_config_unusable",
        "warning": format!("{first_line}; upstreams are not listed"),
        "action": action,
    })
}

#[cfg(test)]
mod status_warning_tests {
    use super::*;

    #[test]
    fn push_status_warning_appends_to_existing_daemon_warnings() {
        let mut value = serde_json::json!({
            "warnings": [{"kind": "manifest_recovery", "warning": "x"}]
        });
        push_status_warning(
            &mut value,
            serde_json::json!({"kind": "persisted_config_unusable", "warning": "y"}),
        );
        let warnings = value["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings.iter().all(serde_json::Value::is_object));
        assert_eq!(warnings[0]["kind"], "manifest_recovery");
        assert_eq!(warnings[1]["kind"], "persisted_config_unusable");
    }

    #[test]
    fn push_status_warning_creates_the_array_when_absent() {
        let mut value = serde_json::json!({"notes": 1});
        push_status_warning(&mut value, serde_json::json!({"kind": "k", "warning": "w"}));
        assert_eq!(
            value["warnings"],
            serde_json::json!([{"kind": "k", "warning": "w"}])
        );
    }

    #[test]
    fn persisted_config_warning_keeps_the_file_and_the_reset_command() {
        let error = anyhow::anyhow!(
            "persisted daemon config /x/cfg.toml for /x/db is no longer usable: bad toml\n\
             Fixing that file is the normal remedy. To deliberately reset, run:\n\n\
             nestweaver daemon --db /x/db start --reset"
        );
        let warning = persisted_config_unusable_warning(&error);
        assert_eq!(warning["kind"], "persisted_config_unusable");
        let text = warning["warning"].as_str().unwrap();
        assert!(text.contains("cfg.toml"), "{text}");
        assert!(text.ends_with("; upstreams are not listed"), "{text}");
        assert_eq!(
            warning["action"],
            "nestweaver daemon --db /x/db start --reset"
        );
        let rendered = crate::format_brain_status_warnings(&[warning]);
        assert!(rendered.contains("cfg.toml"), "{rendered}");
        assert!(rendered.contains("start --reset"), "{rendered}");
    }
}

/// Collect without opening a native graph or using LocalFirst fallback.
fn collect_vault_sources(
    db: &std::path::Path,
    config: Option<&std::path::Path>,
) -> anyhow::Result<serde_json::Value> {
    let start = std::env::current_dir()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(nestweaver_client::vault_inventory::discover(
        db, config, &start,
    ))
}

fn vault_source_summary(source: &serde_json::Value) -> String {
    let mode = source["mode"]
        .as_str()
        .map(|mode| format!(", {mode} mode"))
        .unwrap_or_default();
    let count = source["vault_count"]
        .as_u64()
        .map(|count| count.to_string())
        .unwrap_or_else(|| "unavailable".into());
    format!(
        "Vault source: {} ({}{mode})\n  Vaults: {count}",
        source["source"].as_str().unwrap_or("unknown"),
        source["status"].as_str().unwrap_or("unavailable"),
    )
}

fn print_vault_sources(inventory: &serde_json::Value) {
    let peers = inventory["upstreams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for source in std::iter::once(&inventory["local"]).chain(peers.iter()) {
        println!("{}", vault_source_summary(source));
        if let Some(rows) = source["vaults"].as_array() {
            for row in rows {
                println!(
                    "  {}\n    UID: {}\n    Root: {}",
                    row["name"].as_str().unwrap_or("unknown"),
                    row["uid"].as_str().unwrap_or("unknown"),
                    row["root_path"].as_str().unwrap_or("unknown")
                );
                if let Some(status) = row["mapping_status"].as_str() {
                    println!("    Mapping: {status}");
                    if matches!(status, "unmapped" | "mapping_rejected") {
                        println!(
                            "    Unmapped upstream vault; choose the corresponding local UID explicitly."
                        );
                        if let Some(uid) = row["uid"].as_str() {
                            println!(
                                "    vault_mappings = {{ \"<LOCAL_VAULT_UID>\" = {} }}",
                                serde_json::to_string(uid).unwrap_or_default()
                            );
                        }
                    }
                }
            }
        }
    }
    println!(
        "Inspect with: nestweaver brain list --upstreams --json. Matching roots or titles never create a binding."
    );
}

fn vault_sources_exit_code(inventory: &serde_json::Value) -> i32 {
    let peers = inventory["upstreams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if std::iter::once(&inventory["local"])
        .chain(peers.iter())
        .any(|source| source["status"] != "available")
    {
        EXIT_ERROR
    } else {
        EXIT_SUCCESS
    }
}

#[cfg(test)]
mod vault_source_inventory_tests {
    use super::*;

    #[test]
    fn peer_summary_keeps_mode_and_distinguishes_empty_from_unavailable() {
        let mut source = serde_json::json!({"source":"status-peer", "status":"available", "mode":"fallback", "vault_count":0, "url":"http://user:secret@host", "token":"private-token"});
        assert_eq!(
            vault_source_summary(&source),
            "Vault source: status-peer (available, fallback mode)\n  Vaults: 0"
        );
        source["status"] = serde_json::json!("forbidden");
        source["vault_count"] = serde_json::Value::Null;
        assert_eq!(
            vault_source_summary(&source),
            "Vault source: status-peer (forbidden, fallback mode)\n  Vaults: unavailable"
        );
    }

    #[test]
    fn unavailable_or_forbidden_sources_make_listing_partial_and_nonzero() {
        for status in [
            "unavailable",
            "forbidden",
            "configuration_error",
            "invalid_response",
        ] {
            let inventory = serde_json::json!({"local":{"status":"available"}, "upstreams":[{"status":status,"vault_count":null}]});
            assert_eq!(vault_sources_exit_code(&inventory), EXIT_ERROR);
        }
        assert_eq!(
            vault_sources_exit_code(
                &serde_json::json!({"local":{"status":"unavailable"},"upstreams":[{"status":"available"}]})
            ),
            EXIT_ERROR
        );
        assert_eq!(
            vault_sources_exit_code(
                &serde_json::json!({"local":{"status":"available"},"upstreams":[{"status":"available"}]})
            ),
            EXIT_SUCCESS
        );
    }
}

/// nw-p8p1: the `brain status` lines under "Skipped notes": the first rows
/// with their vault's name and reason (`<vault>: <path> - <reason>`, the
/// `path - reason` form `brain add` and `brain refresh` print), then any
/// further paths bare. A payload without `rows` (an older daemon) prints its
/// paths, minus notes listed again under "Watcher reconciliation pending".
fn skipped_note_lines(
    skipped: &serde_json::Value,
    vaults: Option<&serde_json::Value>,
) -> Vec<String> {
    let vault_name = |root: &str| -> String {
        vaults
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .find(|vault| vault["root_path"].as_str() == Some(root))
            .and_then(|vault| vault["name"].as_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(root)
            .to_string()
    };
    let paths: Vec<&str> = skipped
        .get("paths")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|path| path.as_str())
        .collect();
    let Some(rows) = skipped.get("rows").and_then(|v| v.as_array()) else {
        let owed: std::collections::HashSet<&str> = skipped
            .get("reconciliation_pending_notes")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|note| note.get("path").and_then(|v| v.as_str()))
            .collect();
        return paths
            .into_iter()
            .filter(|path| !owed.contains(path))
            .map(str::to_string)
            .collect();
    };
    let mut lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let field = |key: &str| row.get(key).and_then(|v| v.as_str()).unwrap_or_default();
            let path_and_reason = if field("reason").is_empty() {
                field("path").to_string()
            } else {
                format!("{} - {}", field("path"), field("reason"))
            };
            match row.get("vault_root").and_then(|v| v.as_str()) {
                Some(root) => format!("{}: {path_and_reason}", vault_name(root)),
                None => path_and_reason,
            }
        })
        .collect();
    lines.extend(paths.into_iter().skip(rows.len()).map(str::to_string));
    lines
}

#[cfg(test)]
mod skipped_note_lines_tests {
    use super::skipped_note_lines;

    /// nw-p8p1: `brain status` printed a bare `locked` (no vault, no reason,
    /// so not the remedy the row carries) and listed an owed note twice.
    #[test]
    fn skipped_rows_print_vault_and_reason_and_owed_notes_once() {
        let skipped = serde_json::json!({
            "count": 1,
            "paths": ["locked"],
            "rows": [{
                "vault_root": "/notes/vault",
                "path": "locked",
                "reason_code": "read_error",
                "reason": "directory `locked` could not be searched while refreshing changed notes",
            }],
            "reconciliation_pending": 1,
            "reconciliation_pending_notes": [{
                "path": "/notes/vault/locked/Locked Note.md",
                "reason": "not yet reconciled into the graph",
            }],
        });
        let vaults = serde_json::json!([{"name": "Mine", "root_path": "/notes/vault"}]);
        let lines = skipped_note_lines(&skipped, Some(&vaults));
        assert_eq!(
            lines,
            vec![
                "Mine: locked - directory `locked` could not be searched while refreshing \
                 changed notes"
                    .to_string()
            ]
        );
        assert!(
            !lines.iter().any(|line| line.contains("Locked Note.md")),
            "the owed note is listed once, under pending: {lines:?}"
        );

        // An older payload: bare paths, the owed note filtered out.
        let older = serde_json::json!({
            "count": 2,
            "paths": ["/notes/vault/locked/Locked Note.md", "locked"],
            "reconciliation_pending_notes": [{
                "path": "/notes/vault/locked/Locked Note.md",
                "reason": "not yet reconciled into the graph",
            }],
        });
        assert_eq!(skipped_note_lines(&older, None), vec!["locked".to_string()]);
    }
}

fn vault_last_indexed_text(row: &serde_json::Value) -> String {
    if row["last_indexed_source"] == "unavailable" {
        return "unavailable".into();
    }
    let timestamp = row["last_indexed"].as_str().unwrap_or("never");
    if row["last_indexed_source"] == "file_mtime" {
        format!("{timestamp} (newest note modification time; legacy fallback)")
    } else {
        timestamp.to_string()
    }
}

#[cfg(test)]
mod timestamp_provenance_tests {
    use super::vault_last_indexed_text;

    #[test]
    fn legacy_note_mtime_is_labelled_without_relabelling_completion_time() {
        let fallback =
            serde_json::json!({"last_indexed":"2000-01-01", "last_indexed_source":"file_mtime"});
        assert!(vault_last_indexed_text(&fallback).contains("legacy fallback"));
        let recorded = serde_json::json!({"last_indexed":"2026-11-08", "last_indexed_source":"extension_store"});
        assert_eq!(vault_last_indexed_text(&recorded), "2026-11-08");
        assert_eq!(
            vault_last_indexed_text(
                &serde_json::json!({"last_indexed":null, "last_indexed_source":"unavailable"})
            ),
            "unavailable"
        );
    }
}

// ── nw-972: `--json` documents for brain add / remove / reindex-search and
// detect-implicit-projects ───────────────────────────────────────────────────

/// Print one JSON document on stdout, pretty-printed like the sibling
/// `brain list --json` / `brain refresh --json` output.
fn print_brain_json(value: &serde_json::Value) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// nw-1063: the vault name the daemon registered the run under (its terminal
/// event), falling back to the CLI's own name for an older daemon that sends
/// none.
fn effective_vault_name(
    terminal: Option<&nestweaver_proto::IndexProgress>,
    cli_name: &str,
) -> String {
    terminal
        .and_then(|done| done.vault_name.as_deref())
        .filter(|name| !name.is_empty())
        .unwrap_or(cli_name)
        .to_string()
}

/// The rows and message for a daemon-routed `brain add --json`: the Done event
/// when the daemon sent one with rows, else the rows seen on any event and the
/// stream's own terminal message (an older daemon).
fn add_json_rows_from_daemon(
    terminal: Option<&nestweaver_proto::IndexProgress>,
    seen_skipped: &[nestweaver_proto::IndexSkipDetail],
    done_message: &str,
) -> (String, Vec<RefreshSkipRow>, Vec<RefreshSkipRow>) {
    let skipped_wire = match terminal {
        Some(done) if !done.skipped_files.is_empty() => &done.skipped_files[..],
        _ => seen_skipped,
    };
    let message = terminal.map_or(done_message, |done| done.message.as_str());
    (
        message.to_string(),
        skipped_wire.iter().map(RefreshSkipRow::from_wire).collect(),
        terminal
            .map(|done| {
                done.frontmatter_unparsed
                    .iter()
                    .map(RefreshSkipRow::from_wire)
                    .collect()
            })
            .unwrap_or_default(),
    )
}

/// What a finished `brain remove` did, for [`brain_remove_payload`].
struct BrainRemoveOutcome<'a> {
    /// `removed` or `registration_forgotten`.
    status: &'a str,
    vault: &'a str,
    path: &'a str,
    rows_cleaned: usize,
    notes_dropped: usize,
    reconciliation_failures: &'a [String],
    forgotten_registrations: usize,
}

fn brain_remove_payload(outcome: &BrainRemoveOutcome<'_>) -> serde_json::Value {
    serde_json::json!({
        "status": outcome.status,
        "vault": outcome.vault,
        "path": outcome.path,
        "rows_cleaned": outcome.rows_cleaned,
        "notes_dropped": outcome.notes_dropped,
        "search_index_rebuilt": outcome.reconciliation_failures.is_empty(),
        "reconciliation_failures": outcome.reconciliation_failures,
        "forgotten_registrations": outcome.forgotten_registrations,
    })
}

/// The not-found envelope, shaped like `brain context`'s
/// ([`brain_context_not_found_payload`]): `error`, `status`, `message`.
fn brain_remove_not_found_payload(
    path: &str,
    instance: Option<&str>,
    message: &str,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "error": "not found",
        "status": "not_found",
        "path": path,
        "message": message,
    });
    if let Some(instance) = instance {
        payload["instance"] = instance.into();
    }
    payload
}

fn brain_reindex_search_payload(
    document_count: u64,
    sidecar: &std::path::Path,
    route: &str,
) -> serde_json::Value {
    serde_json::json!({
        "document_count": document_count,
        "sidecar": sidecar.display().to_string(),
        "route": route,
    })
}

/// The `publication` object the daemon's `detect_implicit_projects` returns,
/// for the direct route so both routes print one shape.
fn implicit_project_publication_json(
    publication: &nestweaver_engine::manifest::GraphMutationPublicationOutcome,
) -> serde_json::Value {
    use nestweaver_engine::manifest::GraphMutationPublicationDisposition as Disposition;
    let disposition = match publication.disposition {
        Disposition::ConfirmedNoChange => "confirmed_no_change",
        Disposition::CommittedComplete => "committed_complete",
        Disposition::CommittedDegraded => "committed_degraded",
    };
    serde_json::json!({
        "disposition": disposition,
        "generation_before": publication.generation_before,
        "generation_after": publication.generation_after,
        "warnings": publication.warnings.iter().map(|warning| {
            serde_json::json!({"stage": warning.stage, "message": warning.message})
        }).collect::<Vec<_>>(),
    })
}

/// `detect-implicit-projects --json` from the direct route's engine result.
/// The skip lists are a dry-run disclosure; an apply prints them empty so both
/// modes and both routes share one shape.
pub(crate) fn detect_implicit_projects_json_document(
    detected: &nestweaver_engine::project::ImplicitProjectDetectionResult,
    dry_run: bool,
) -> anyhow::Result<serde_json::Value> {
    let (missing, symlinks) = if dry_run {
        (
            serde_json::to_value(&detected.skipped_missing_entry)?,
            serde_json::to_value(&detected.skipped_symlink)?,
        )
    } else {
        (serde_json::json!([]), serde_json::json!([]))
    };
    Ok(serde_json::json!({
        "dry_run": dry_run,
        "projects": detected.projects,
        "skipped_missing_entry": missing,
        "skipped_symlink": symlinks,
        "publication": implicit_project_publication_json(&detected.publication),
    }))
}

/// `detect-implicit-projects --json` from the daemon's payload. A pre-publication
/// daemon answers a bare array of slugs; it becomes the same object with a
/// `null` publication.
pub(crate) fn detect_implicit_projects_json_from_daemon(
    payload: &serde_json::Value,
    dry_run: bool,
) -> anyhow::Result<serde_json::Value> {
    let projects = if payload.is_array() {
        payload.clone()
    } else {
        payload["projects"].clone()
    };
    let projects: Vec<String> = serde_json::from_value(projects)
        .context("decode detected implicit projects from the daemon")?;
    let list = |key: &str| {
        payload
            .get(key)
            .filter(|value| value.is_array())
            .cloned()
            .unwrap_or_else(|| serde_json::json!([]))
    };
    Ok(serde_json::json!({
        "dry_run": dry_run,
        "projects": projects,
        "skipped_missing_entry": list("skipped_missing_entry"),
        "skipped_symlink": list("skipped_symlink"),
        "publication": payload.get("publication").cloned().unwrap_or(serde_json::Value::Null),
    }))
}

/// Print the `detect-implicit-projects` document and pick the exit code: a
/// degraded publication stays `EXIT_ERROR`, with its warnings on stderr, as in
/// the text mode.
pub(crate) fn finish_detect_implicit_projects_json(
    document: &serde_json::Value,
) -> anyhow::Result<(i32, Option<String>)> {
    print_brain_json(document)?;
    let publication = &document["publication"];
    if let Some(warnings) = publication["warnings"].as_array() {
        for warning in warnings {
            eprintln!(
                "Warning: graph mutation committed, but publication stage '{}' is degraded: {}",
                warning["stage"].as_str().unwrap_or("unknown"),
                warning["message"].as_str().unwrap_or("unknown failure")
            );
        }
    }
    let degraded = publication["disposition"].as_str() == Some("committed_degraded");
    Ok((if degraded { EXIT_ERROR } else { EXIT_SUCCESS }, None))
}

#[cfg(test)]
mod brain_json_document_tests {
    use super::*;

    #[test]
    fn remove_payload_reports_search_index_state_from_the_failures() {
        let ok = brain_remove_payload(&BrainRemoveOutcome {
            status: "removed",
            vault: "v",
            path: "/p",
            rows_cleaned: 1,
            notes_dropped: 3,
            reconciliation_failures: &[],
            forgotten_registrations: 0,
        });
        assert_eq!(ok["search_index_rebuilt"], true);
        assert_eq!(ok["notes_dropped"], 3);
        let failures = ["tantivy: locked".to_string()];
        let degraded = brain_remove_payload(&BrainRemoveOutcome {
            status: "removed",
            vault: "v",
            path: "/p",
            rows_cleaned: 1,
            notes_dropped: 3,
            reconciliation_failures: &failures,
            forgotten_registrations: 0,
        });
        assert_eq!(degraded["search_index_rebuilt"], false);
        assert_eq!(
            degraded["reconciliation_failures"],
            serde_json::json!(["tantivy: locked"])
        );
    }

    #[test]
    fn not_found_payload_carries_the_instance_only_when_given() {
        let plain = brain_remove_not_found_payload("/p", None, "gone");
        assert_eq!(plain["error"], "not found");
        assert_eq!(plain["status"], "not_found");
        assert!(plain.get("instance").is_none());
        let scoped = brain_remove_not_found_payload("/p", Some("i"), "gone");
        assert_eq!(scoped["instance"], "i");
    }

    #[test]
    fn reindex_payload_names_the_route() {
        let value = brain_reindex_search_payload(4, std::path::Path::new("/s"), "daemon");
        assert_eq!(value["document_count"], 4);
        assert_eq!(value["route"], "daemon");
        assert_eq!(value["sidecar"], "/s");
    }

    #[test]
    fn detect_from_a_legacy_daemon_array_has_the_object_shape() {
        let value =
            detect_implicit_projects_json_from_daemon(&serde_json::json!(["a", "b"]), false)
                .unwrap();
        assert_eq!(value["projects"], serde_json::json!(["a", "b"]));
        assert_eq!(value["dry_run"], false);
        assert_eq!(value["skipped_missing_entry"], serde_json::json!([]));
        assert_eq!(value["skipped_symlink"], serde_json::json!([]));
        assert!(value["publication"].is_null());
    }

    #[test]
    fn detect_from_the_daemon_keeps_symlink_skips_and_publication() {
        let payload = serde_json::json!({
            "projects": [],
            "skipped_symlink": [{"path": "Workspaces/L", "position": "folder"}],
            "publication": {"disposition": "committed_degraded", "warnings": [
                {"stage": "s", "message": "m"}]},
        });
        let value = detect_implicit_projects_json_from_daemon(&payload, true).unwrap();
        assert_eq!(value["skipped_symlink"][0]["position"], "folder");
        assert_eq!(value["publication"]["disposition"], "committed_degraded");
        assert_eq!(value["dry_run"], true);
    }

    #[test]
    fn add_rows_prefer_the_done_event_and_fall_back_to_seen_rows() {
        let seen = [nestweaver_proto::IndexSkipDetail {
            path: "a.md".into(),
            reason_code: "oversized".into(),
            detail: "big".into(),
            ..Default::default()
        }];
        let (message, skipped, unparsed) = add_json_rows_from_daemon(None, &seen, "done");
        assert_eq!(message, "done");
        assert_eq!(skipped.len(), 1);
        assert!(unparsed.is_empty());
        let done = nestweaver_proto::IndexProgress {
            message: "from done".into(),
            ..Default::default()
        };
        let (message, skipped, _) = add_json_rows_from_daemon(Some(&done), &seen, "done");
        assert_eq!(message, "from done");
        assert_eq!(skipped.len(), 1);
    }

    /// nw-1063: the daemon's stored name wins; an older daemon (no name) or an
    /// empty one falls back to the CLI-derived name.
    #[test]
    fn effective_vault_name_prefers_the_daemon_name_and_falls_back() {
        assert_eq!(effective_vault_name(None, "from-cli"), "from-cli");
        let unnamed = nestweaver_proto::IndexProgress::default();
        assert_eq!(effective_vault_name(Some(&unnamed), "from-cli"), "from-cli");
        let empty = nestweaver_proto::IndexProgress {
            vault_name: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(effective_vault_name(Some(&empty), "from-cli"), "from-cli");
        let named = nestweaver_proto::IndexProgress {
            vault_name: Some("two-d".into()),
            ..Default::default()
        };
        assert_eq!(effective_vault_name(Some(&named), "from-cli"), "two-d");
    }
}
