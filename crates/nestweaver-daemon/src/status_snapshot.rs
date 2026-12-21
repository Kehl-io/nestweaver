//! Last completed graph observations for the diagnostic status RPC only.
//! Refreshes use the normal blocking dispatch and are retained by daemon shutdown.
use super::*;
use sha2::{Digest, Sha256};

const CAPACITY: usize = 8;
const MAX_AGE: Duration = Duration::from_secs(30);
/// Total time a caller without its own observation waits for one.
const OBSERVATION_WAIT: Duration = Duration::from_secs(3);
const RECHECK_SLICE: Duration = Duration::from_millis(100);

#[derive(Clone, PartialEq, Eq)]
struct Key {
    principal: [u8; 32],
    policy_enabled: bool,
    args: String,
    profile: nestweaver_schema::ToolDeliveryProfile,
}

#[derive(Clone)]
struct Observation {
    value: serde_json::Value,
    generation: u64,
    publication: u64,
    captured: std::time::Instant,
    captured_unix_ms: u128,
}

struct Entry {
    key: Key,
    observation: Option<Observation>,
    reserved: bool,
    // Only a stale or missing observation actually requested by a caller
    // (or the initial prewarm) deserves a refresh pass.
    refresh_requested: bool,
}

#[derive(Default)]
struct RefreshTask {
    // A pass may already have retired its claim on demand while its task
    // still exists. A successor retains and joins that task before new work.
    accepting: bool,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(test)]
struct RetirementGate {
    retired: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Default)]
pub(super) struct StatusSnapshots {
    entries: std::sync::Mutex<Vec<Entry>>,
    changed: tokio::sync::Notify,
    refresh: std::sync::Mutex<RefreshTask>,
    /// Test seam: count refresh dispatches and optionally fail them.
    #[cfg(test)]
    dispatch_attempts: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    fail_dispatch: AtomicBool,
    /// Test seam: delay each refresh dispatch by this many milliseconds.
    #[cfg(test)]
    dispatch_delay_ms: std::sync::atomic::AtomicU64,
    /// Pause a test pass after atomic retirement but before its task exits.
    #[cfg(test)]
    retirement_gate: std::sync::Mutex<Option<RetirementGate>>,
}

#[cfg(test)]
impl StatusSnapshots {
    /// Test seam: edit every cached observation, as one captured before an
    /// event (a migration starting) would read.
    pub(super) fn rewrite_observations_for_test(&self, edit: impl Fn(&mut serde_json::Value)) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        for observation in entries.iter_mut().filter_map(|e| e.observation.as_mut()) {
            edit(&mut observation.value);
        }
    }
}

fn capture_blocked(state: &DaemonState) -> bool {
    state.write_gate.holder_snapshot().is_some()
        || state.store.index_publication_owner_snapshot().is_some()
        || state.indexing_active.load(Ordering::Acquire)
}

fn fence(state: &DaemonState) -> (u64, u64) {
    (
        state.store.graph_generation(),
        state.store.index_publication_revision(),
    )
}

fn needs_refresh(state: &DaemonState, observation: &Observation) -> bool {
    fence(state) != (observation.generation, observation.publication)
        || observation.captured.elapsed() >= MAX_AGE
}

fn stale(state: &DaemonState, observation: &Observation) -> bool {
    capture_blocked(state)
        || nestweaver_engine::index_publication::status(&state.db_path).dirty
        || needs_refresh(state, observation)
}

pub(super) fn runtime_status_scope(
    state: &DaemonState,
    extensions: &tonic::Extensions,
) -> Result<(bool, nestweaver_engine::authz::VisibleRepos), Status> {
    use nestweaver_engine::authz::{Identity, VisibleRepos};
    let identity = extensions.get::<Identity>().unwrap_or(&Identity::Anonymous);
    let enabled = state.permission_source.is_enabled();
    // This is the existing status admission contract, before any graph read.
    if enabled && !matches!(identity, Identity::Admin) {
        return Err(Status::permission_denied(
            "BrainStatus requires an administrator while repository authorization is enabled",
        ));
    }
    // Administrators resolve without a repository catalogue; this preserves
    // the permission source's decision instead of substituting a caller scope.
    // A custom source returning a restricted scope still fails closed through
    // the same MCP admission used by ordinary dispatch.
    let visible = if enabled {
        state.permission_source.visible_repos(identity, &[])
    } else {
        VisibleRepos::All
    };
    Ok((enabled, visible))
}

fn key(
    state: &DaemonState,
    extensions: &tonic::Extensions,
    args: serde_json::Value,
) -> Result<Key, Status> {
    use nestweaver_engine::authz::Identity;
    let identity = extensions.get::<Identity>().unwrap_or(&Identity::Anonymous);
    let (enabled, visible) = runtime_status_scope(state, extensions)?;
    let args = nestweaver_mcp::tools::admit_tool_arguments("brain_status", args, Some(&visible))
        .map_err(|error| dispatch_err_to_status("brain_status", error))?;
    let mut principal = Sha256::new();
    match identity {
        Identity::Admin => principal.update(b"admin"),
        Identity::Anonymous => principal.update(b"anonymous"),
        Identity::Token(token) => {
            principal.update(b"query:");
            principal.update(token.as_bytes());
        }
    }
    let uid = extensions
        .get::<tonic::transport::server::UdsConnectInfo>()
        .and_then(|info| info.peer_cred.as_ref())
        .map(|cred| cred.uid())
        // No UDS peer on bearer/embedded requests; authenticated Identity still
        // distinguishes those principals. The daemon's UID is stable, not PID.
        .unwrap_or_else(|| unsafe { libc::geteuid() });
    principal.update(b"uid:");
    principal.update(uid.to_le_bytes());
    Ok(Key {
        principal: principal.finalize().into(),
        policy_enabled: enabled,
        args: serde_json::to_string(&args).map_err(|e| Status::invalid_argument(e.to_string()))?,
        profile: extensions
            .get::<nestweaver_schema::ToolDeliveryProfile>()
            .copied()
            .unwrap_or_default(),
    })
}

pub(super) enum StatusArguments<'a> {
    Json(&'a str),
    Value(serde_json::Value),
}

impl DaemonService {
    /// Cached status retains the same activity, timeout and metrics contract
    /// as ordinary tool dispatch; only graph observation is asynchronous.
    pub(super) async fn guarded_status_snapshot(
        &self,
        args: StatusArguments<'_>,
        extensions: &tonic::Extensions,
        current_only: bool,
    ) -> Result<serde_json::Value, Status> {
        self.guarded_runtime_read("brain_status", async {
            let args = match args {
                StatusArguments::Json(raw) => serde_json::from_str(raw).map_err(|error| {
                    Status::invalid_argument(format!("invalid JSON arguments: {error}"))
                })?,
                StatusArguments::Value(args) => args,
            };
            self.status_snapshot(args, extensions, current_only).await
        })
        .await
    }

    async fn guarded_runtime_read<T>(
        &self,
        tool: &str,
        handler: impl std::future::Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        let _activity = ConnectionGuard::read(&self.state);
        let started = Instant::now();
        nestweaver_web::routes::metrics::GRPC_REQUESTS
            .with_label_values(&[tool])
            .inc();
        let timeout = self.state.safeguards.effective_timeout(tool, None);
        let cancel = Arc::new(AtomicBool::new(false));
        let _disconnect = arm_disconnect_cancel(cancel.clone());
        let response = if self.state.server_mode {
            with_safeguard_cancellable(tool, &self.state.safeguards, None, cancel, handler).await
        } else {
            handler.await
        };
        let elapsed = started.elapsed();
        nestweaver_web::routes::metrics::QUERY_DURATION
            .with_label_values(&[tool])
            .observe(elapsed.as_secs_f64());
        if elapsed >= timeout.mul_f64(0.8) {
            nestweaver_web::routes::metrics::SLOW_QUERIES.inc();
        }
        if response.is_err() {
            nestweaver_web::routes::metrics::QUERY_ERRORS
                .with_label_values(&[tool])
                .inc();
        }
        response
    }

    pub(super) async fn runtime_effective_config(
        &self,
        extensions: &tonic::Extensions,
    ) -> Result<EffectiveConfig, Status> {
        self.guarded_runtime_read("get_effective_config", async {
            let (_, visible) = runtime_status_scope(&self.state, extensions)?;
            nestweaver_mcp::tools::admit_tool_arguments(
                "brain_status",
                serde_json::json!({}),
                Some(&visible),
            )
            .map_err(|error| dispatch_err_to_status("brain_status", error))?;
            Ok(effective_config_proto(&self.state.effective_config))
        })
        .await
    }

    pub(super) fn http_brain_status_provider(
        state: Arc<DaemonState>,
    ) -> nestweaver_mcp::http::BrainStatusProvider {
        Arc::new(move |args, identity, profile| {
            let state = state.clone();
            Box::pin(async move {
                let mut request = Request::new(JsonRequest {
                    args_json: args.to_string(),
                });
                request.extensions_mut().insert(identity);
                request.extensions_mut().insert(profile);
                let response = DaemonService::new(state).brain_status_json(request).await?;
                Ok(serde_json::from_str(&response.into_inner().result_json)?)
            })
        })
    }

    pub(super) async fn status_snapshot(
        &self,
        args: serde_json::Value,
        extensions: &tonic::Extensions,
        current_only: bool,
    ) -> Result<serde_json::Value, Status> {
        let key = key(&self.state, extensions, args)?;
        tracing::debug!(profile = ?key.profile, "status snapshot requested");
        let wait = self.state.status_snapshots.changed.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        let observation = {
            let mut entries = self
                .state
                .status_snapshots
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = entries.iter().find(|e| e.key == key) {
                entry.observation.clone()
            } else {
                if entries.len() == CAPACITY {
                    let index = entries
                        .iter()
                        .position(|entry| !entry.reserved)
                        .ok_or_else(|| {
                            Status::unavailable("status observation capacity is reserved")
                        })?;
                    entries.remove(index);
                }
                entries.push(Entry {
                    key: key.clone(),
                    observation: None,
                    reserved: false,
                    refresh_requested: false,
                });
                None
            }
        };
        // A new principal/argument frame never borrows another caller's cache.
        // Missing observations while indexing fail quickly rather than queue
        // graph reads behind a native transaction.
        // True once a pass that began after this key was registered has been
        // started; if such a pass ends without filling the key, stop waiting.
        let mut own_pass_started = self.kick_status_refresh(&key);
        let observation = match observation {
            Some(value) => value,
            None if capture_blocked(&self.state) => {
                return Err(Status::unavailable(
                    "brain status has no completed observation for this caller while indexing",
                ));
            }
            None => {
                // Wait for this key's own observation. Another key finishing
                // wakes every waiter, so re-check after each wake; re-kick so a
                // refresh that started before this key existed does not strand it.
                let deadline = tokio::time::Instant::now() + OBSERVATION_WAIT;
                loop {
                    let found = self
                        .state
                        .status_snapshots
                        .entries
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .find(|e| e.key == key)
                        .map(|e| e.observation.clone());
                    match found {
                        Some(Some(value)) => break value,
                        Some(None) => {}
                        None => {
                            return Err(Status::unavailable(
                                "brain status observation was evicted; retry shortly",
                            ));
                        }
                    }
                    if capture_blocked(&self.state) {
                        return Err(Status::unavailable(
                            "brain status has no completed observation for this caller while indexing",
                        ));
                    }
                    let now = tokio::time::Instant::now();
                    if now >= deadline {
                        return Err(Status::unavailable(
                            "brain status observation is being refreshed; retry shortly",
                        ));
                    }
                    // A pass that started before this key existed cannot fill it,
                    // so re-kick at most once, after that pass has ended. A pass
                    // started after registration that ended without filling the
                    // key (a failed or fenced read) is final: fail promptly
                    // rather than re-reading a failing store until the deadline.
                    if !self.refresh_running() {
                        if own_pass_started {
                            return Err(Status::unavailable(
                                "brain status observation is being refreshed; retry shortly",
                            ));
                        }
                        own_pass_started = self.kick_status_refresh(&key);
                    }
                    wait.set(self.state.status_snapshots.changed.notified());
                    wait.as_mut().enable();
                    // A bounded slice also covers a wake missed between the
                    // check above and arming, and a refresh task that ended.
                    let slice = (deadline - now).min(RECHECK_SLICE);
                    let _ = tokio::time::timeout(slice, wait.as_mut()).await;
                }
            }
        };
        let is_busy = capture_blocked(&self.state);
        let is_stale = is_busy || stale(&self.state, &observation);
        // The typed protobuf has no place to disclose last-observed counts.
        if current_only && is_stale {
            return Err(Status::unavailable(
                "current brain status is busy; use BrainStatusJson for explicitly last-observed counts",
            ));
        }
        let mut value = observation.value;
        value["status_observation"] = serde_json::json!({
            "cached": true,
            "stale": is_stale,
            "busy": is_busy,
            "as_of_generation": observation.generation,
            "as_of_publication_revision": observation.publication,
            "captured_unix_ms": observation.captured_unix_ms,
            "age_ms": observation.captured.elapsed().as_millis(),
            "graph_annotations_as_of_observation": true,
        });
        // These disclosures use only atomics, owned in-memory state and
        // sidecar files. Never call graph-derived annotations on a cache hit.
        value["index_publication"] = nestweaver_mcp::tools::publication_status_json(
            &nestweaver_engine::index_publication::status(&self.state.db_path),
        );
        value["index_publication_owner"] = self.state.store.index_publication_owner_snapshot()
            .map(|(token, operation, age_secs)| serde_json::json!({"token":token,"operation":operation,"age_secs":age_secs}))
            .unwrap_or(serde_json::Value::Null);
        value["code_links"] =
            nestweaver_engine::code_links::code_links_status_json(Some(&self.state.db_path));
        value["cross_repo_links"] =
            nestweaver_engine::cross_repo_links::cross_repo_links_status_json(Some(
                &self.state.db_path,
            ));
        let (skipped, near) = nestweaver_engine::index_md::skipped_notes_status_json_for_store(
            &self.state.store,
            Some(&self.state.db_path),
        );
        value["skipped_notes"] = skipped;
        value["notes_near_size_limit"] = near;
        // Only runtime progress is overlaid here; record identity and policy
        // diagnostics remain explicitly as of the fenced graph observation.
        let in_progress = vault_derivation::in_progress_json(&self.state);
        if value.get("vault_derivation").is_some() || !in_progress.is_null() {
            if !value["vault_derivation"].is_object() {
                value["vault_derivation"] = serde_json::json!({});
            }
            value["vault_derivation"]["in_progress"] = in_progress.clone();
        }
        // The compatibility rows were captured with the observation; mark the
        // vault the daemon is re-deriving right now. No record lookup here:
        // a cache hit reads only atomics, memory and sidecars.
        vault_derivation::reconcile_vault_refresh_rows(
            &mut value,
            &in_progress,
            |_| None,
            self.state.read_only,
        );

        Ok(value)
    }

    /// Returns true when this call started a new refresh pass. Mark demand
    /// and test retirement under the same lock the worker uses to stop
    /// accepting work. A stale-returning caller cannot strand its request in
    /// the last few instructions of a retiring task.
    fn kick_status_refresh(&self, key: &Key) -> bool {
        let mut refresh = self
            .state
            .status_snapshots
            .refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.state.shutdown_started.load(Ordering::Acquire) || capture_blocked(&self.state) {
            return false;
        }
        {
            let mut entries = self
                .state
                .status_snapshots
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(entry) = entries.iter_mut().find(|entry| &entry.key == key) else {
                return false;
            };
            if entry
                .observation
                .as_ref()
                .is_some_and(|o| !needs_refresh(&self.state, o))
            {
                return false;
            }
            entry.refresh_requested = true;
        }
        if refresh.accepting
            && refresh
                .task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return false;
        }
        let previous = refresh.task.take();
        refresh.accepting = true;
        let state = self.state.clone();
        refresh.task = Some(tokio::spawn(async move {
            if let Some(previous) = previous
                && let Err(error) = previous.await
            {
                tracing::error!(%error, "previous status refresh task failed");
            }
            DaemonService::new(state)
                .refresh_status_observations()
                .await;
        }));
        true
    }

    fn refresh_running(&self) -> bool {
        let refresh = self
            .state
            .status_snapshots
            .refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        refresh.accepting
            && refresh
                .task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
    }

    /// Claim the next requested key, giving missing observations priority
    /// over stale ones. The lock order is refresh then entries, as in
    /// kick_status_refresh. An empty or blocked pass atomically retires its
    /// acceptance of new demand before releasing either lock.
    fn next_refresh_key(&self) -> Option<Key> {
        let mut refresh = self
            .state
            .status_snapshots
            .refresh
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut entries = self
            .state
            .status_snapshots
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.state.shutdown_started.load(Ordering::Acquire) || capture_blocked(&self.state) {
            // Callers receive stale observations or a quick busy response
            // while publishing. A future request can retry after the write.
            for entry in entries.iter_mut() {
                entry.refresh_requested = false;
            }
            refresh.accepting = false;
            return None;
        }
        let index = entries
            .iter()
            .position(|e| e.refresh_requested && e.observation.is_none())
            .or_else(|| {
                entries.iter().position(|e| {
                    e.refresh_requested
                        && e.observation
                            .as_ref()
                            .is_some_and(|o| needs_refresh(&self.state, o))
                })
            });
        let Some(index) = index else {
            refresh.accepting = false;
            return None;
        };
        let entry = &mut entries[index];
        // A request is consumed on attempt, including a failed/fenced read.
        entry.refresh_requested = false;
        Some(entry.key.clone())
    }

    async fn refresh_status_observations(&self) {
        while let Some(key) = self.next_refresh_key() {
            tracing::debug!(profile = ?key.profile, "status snapshot build started");
            let before = fence(&self.state);
            let args = match serde_json::from_str(&key.args) {
                Ok(args) => args,
                Err(_) => continue,
            };
            // Exactly one lifecycle-owned refresh at a time; inner dispatch
            // supplies all MCP thread-local context and graph annotations.
            #[cfg(test)]
            self.state
                .status_snapshots
                .dispatch_attempts
                .fetch_add(1, Ordering::AcqRel);
            #[cfg(test)]
            {
                let delay_ms = self
                    .state
                    .status_snapshots
                    .dispatch_delay_ms
                    .load(Ordering::Acquire);
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
            #[cfg(test)]
            let injected = self
                .state
                .status_snapshots
                .fail_dispatch
                .load(Ordering::Acquire);
            #[cfg(not(test))]
            let injected = false;
            let result = if injected {
                Err(Status::internal("injected status dispatch failure"))
            } else {
                self.dispatch_tool_json_inner(
                    "brain_status",
                    args,
                    Arc::new(AtomicBool::new(false)),
                    nestweaver_engine::authz::VisibleRepos::All,
                    key.profile,
                )
                .await
            };
            let observation = match result {
                Ok(value) if !capture_blocked(&self.state) && fence(&self.state) == before => {
                    Some(Observation {
                        value,
                        generation: before.0,
                        publication: before.1,
                        captured: std::time::Instant::now(),
                        captured_unix_ms: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis(),
                    })
                }
                _ => None,
            };
            if let Some(entry) = self
                .state
                .status_snapshots
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter_mut()
                .find(|e| e.key == key)
            {
                // Any demand for this key while the attempt was in flight is
                // covered by that attempt, even if it failed or was fenced.
                // A later request can explicitly retry.
                entry.refresh_requested = false;
                if let Some(observation) = observation {
                    entry.observation = Some(observation);
                    self.state.status_snapshots.changed.notify_waiters();
                }
            }
        }
        #[cfg(test)]
        {
            let gate = self
                .state
                .status_snapshots
                .retirement_gate
                .lock()
                .unwrap()
                .take();
            if let Some(gate) = gate {
                let _ = gate.retired.send(());
                let _ = gate.release.await;
            }
        }
    }

    pub(super) async fn prewarm_status_observations(&self) {
        // UDS clients are admitted as the local administrator. The otherwise
        // identical no-transport identity is useful to embedded callers.
        for identity in [
            nestweaver_engine::authz::Identity::Admin,
            nestweaver_engine::authz::Identity::Anonymous,
        ] {
            let mut extensions = tonic::Extensions::new();
            extensions.insert(identity);
            for profile in [
                nestweaver_schema::ToolDeliveryProfile::FullCli,
                nestweaver_schema::ToolDeliveryProfile::BoundedMcp,
            ] {
                extensions.insert(profile);
                if let Ok(key) = key(&self.state, &extensions, serde_json::json!({})) {
                    self.state
                        .status_snapshots
                        .entries
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Entry {
                            key,
                            observation: None,
                            reserved: true,
                            refresh_requested: true,
                        });
                }
            }
        }
        self.refresh_status_observations().await;
        // An interrupted startup prewarm is not demand from a future caller.
        for entry in self
            .state
            .status_snapshots
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter_mut()
        {
            if entry.reserved {
                entry.refresh_requested = false;
            }
        }
    }
}

/// Stop admission first; join after writers drain, before authority teardown.
pub(super) async fn drain_status_refresh(state: &DaemonState) {
    let task = state
        .status_snapshots
        .refresh
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .task
        .take();
    if let Some(task) = task
        && let Err(error) = task.await
    {
        tracing::error!(%error, "status refresh task failed while draining");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token_request(token: &str) -> Request<JsonRequest> {
        let mut request = Request::new(JsonRequest {
            args_json: "{}".into(),
        });
        request
            .extensions_mut()
            .insert(nestweaver_engine::authz::Identity::Token(token.into()));
        request
    }

    fn token_key(state: &DaemonState, token: &str) -> Key {
        let mut extensions = tonic::Extensions::new();
        extensions.insert(nestweaver_engine::authz::Identity::Token(token.into()));
        key(state, &extensions, serde_json::json!({})).unwrap()
    }

    fn observation_now(state: &DaemonState) -> Observation {
        let (generation, publication) = fence(state);
        Observation {
            value: serde_json::json!({}),
            generation,
            publication,
            captured: std::time::Instant::now(),
            captured_unix_ms: 0,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_key_waits_for_its_own_observation_when_another_key_completes_first() {
        let state = super::super::startup_helper_tests::test_state_with_writer();
        // Park the refresh slot so only this test fills entries.
        *state.status_snapshots.refresh.lock().unwrap() = RefreshTask {
            accepting: true,
            task: Some(tokio::spawn(std::future::pending())),
        };
        let key_b = token_key(&state, "other");
        state.status_snapshots.entries.lock().unwrap().push(Entry {
            key: key_b.clone(),
            observation: None,
            reserved: false,
            refresh_requested: false,
        });
        let key_a = token_key(&state, "first");
        let request_state = state.clone();
        let call = tokio::spawn(async move {
            DaemonService::new(request_state)
                .brain_status_json(token_request("first"))
                .await
        });
        // Wait until the call has registered its own empty entry.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !state
                .status_snapshots
                .entries
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.key == key_a)
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("call registers its entry");
        // Key B completes first and wakes every waiter.
        let observed = observation_now(&state);
        for entry in state.status_snapshots.entries.lock().unwrap().iter_mut() {
            if entry.key == key_b {
                entry.observation = Some(observed.clone());
            }
        }
        state.status_snapshots.changed.notify_waiters();
        tokio::time::sleep(Duration::from_millis(700)).await;
        for entry in state.status_snapshots.entries.lock().unwrap().iter_mut() {
            if entry.key == key_a {
                entry.observation = Some(observed.clone());
            }
        }
        state.status_snapshots.changed.notify_waiters();
        let response = call.await.unwrap();
        let pending = state
            .status_snapshots
            .refresh
            .lock()
            .unwrap()
            .task
            .take()
            .unwrap();
        pending.abort();
        let _ = pending.await;
        response.expect("key A returns its own observation");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_key_added_during_a_running_refresh_is_refreshed() {
        let state = super::super::startup_helper_tests::test_state_with_writer();
        // A refresh already running when the key is added: it ends without
        // filling the new key, so the caller must trigger another pass.
        *state.status_snapshots.refresh.lock().unwrap() = RefreshTask {
            accepting: true,
            task: Some(tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(300)).await;
            })),
        };
        let response = DaemonService::new(state.clone())
            .brain_status_json(token_request("late"))
            .await;
        state.shutdown_started.store(true, Ordering::Release);
        drain_status_refresh(&state).await;
        response.expect("a key added mid-refresh gets its first observation");
    }

    /// nw-zfz0: a waiting caller's key is read before stale requested keys.
    /// Four reserved keys are stale and pending, and each read takes 1 s; the new key was
    /// fifth in insertion order (about 5 s, past the 3 s wait) before the
    /// next key was chosen anew after each read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waiting_callers_key_is_refreshed_before_stale_prewarmed_keys() {
        let state = super::super::startup_helper_tests::test_state_with_writer();
        let stale_observation = {
            let mut observation = observation_now(&state);
            // A fence mismatch makes the observation need a refresh.
            observation.generation = observation.generation.wrapping_add(1);
            observation
        };
        for name in ["reserved-1", "reserved-2", "reserved-3", "reserved-4"] {
            state.status_snapshots.entries.lock().unwrap().push(Entry {
                key: token_key(&state, name),
                observation: Some(stale_observation.clone()),
                reserved: true,
                refresh_requested: true,
            });
        }
        state
            .status_snapshots
            .dispatch_delay_ms
            .store(1000, Ordering::Release);
        let started = std::time::Instant::now();
        let response = DaemonService::new(state.clone())
            .brain_status_json(token_request("newcomer"))
            .await;
        let elapsed = started.elapsed();
        state.shutdown_started.store(true, Ordering::Release);
        drain_status_refresh(&state).await;
        response.expect("the new key is read first, within the 3 s wait");
        assert!(elapsed < OBSERVATION_WAIT, "took {elapsed:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stale_status_refresh_only_builds_the_requested_profile() {
        let state = super::super::startup_helper_tests::test_state_with_writer();
        let service = DaemonService::new(state.clone());
        service.prewarm_status_observations().await;
        let startup_attempts = state
            .status_snapshots
            .dispatch_attempts
            .load(Ordering::Acquire);
        assert_eq!(
            startup_attempts, 4,
            "startup still warms both principals and profiles"
        );
        let request = |profile| {
            let mut request = Request::new(JsonRequest {
                args_json: "{}".into(),
            });
            request.extensions_mut().insert(profile);
            request
        };
        // Fresh hits must not leave latent demand that later expires.
        let fresh = service
            .brain_status_json(request(nestweaver_schema::ToolDeliveryProfile::FullCli))
            .await
            .unwrap();
        assert!(
            fresh
                .into_inner()
                .result_json
                .contains("status_observation")
        );
        let requested = key(
            &state,
            request(nestweaver_schema::ToolDeliveryProfile::BoundedMcp).extensions(),
            serde_json::json!({}),
        )
        .unwrap();
        let age = std::time::Instant::now() - MAX_AGE - Duration::from_secs(1);
        {
            let mut entries = state.status_snapshots.entries.lock().unwrap();
            for entry in entries.iter_mut() {
                assert!(!entry.refresh_requested);
                entry.observation.as_mut().unwrap().captured = age;
            }
        }
        let stale_reply = service
            .brain_status_json(request(nestweaver_schema::ToolDeliveryProfile::BoundedMcp))
            .await
            .unwrap()
            .into_inner();
        let value: serde_json::Value = serde_json::from_str(&stale_reply.result_json).unwrap();
        assert_eq!(value["status_observation"]["stale"], true, "{value}");
        drain_status_refresh(&state).await;
        assert_eq!(
            state
                .status_snapshots
                .dispatch_attempts
                .load(Ordering::Acquire),
            startup_attempts + 1
        );
        let entries = state.status_snapshots.entries.lock().unwrap();
        for entry in entries.iter() {
            let captured = entry.observation.as_ref().unwrap().captured;
            assert!(!entry.refresh_requested);
            if entry.key == requested {
                assert!(captured > age);
            } else {
                assert_eq!(captured, age, "unrequested observation was rebuilt");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_request_during_pass_retirement_starts_a_successor() {
        use nestweaver_schema::ToolDeliveryProfile;
        let state = super::super::startup_helper_tests::test_state_with_writer();
        let service = DaemonService::new(state.clone());
        service.prewarm_status_observations().await;
        let startup_attempts = state
            .status_snapshots
            .dispatch_attempts
            .load(Ordering::Acquire);
        let age = std::time::Instant::now() - MAX_AGE - Duration::from_secs(1);
        for entry in state.status_snapshots.entries.lock().unwrap().iter_mut() {
            entry.observation.as_mut().unwrap().captured = age;
        }
        let (retired, wait_retired) = tokio::sync::oneshot::channel();
        let (release, wait_release) = tokio::sync::oneshot::channel();
        *state.status_snapshots.retirement_gate.lock().unwrap() = Some(RetirementGate {
            retired,
            release: wait_release,
        });
        let request = |profile| {
            let mut request = Request::new(JsonRequest {
                args_json: "{}".into(),
            });
            request.extensions_mut().insert(profile);
            request
        };
        service
            .brain_status_json(request(ToolDeliveryProfile::FullCli))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), wait_retired)
            .await
            .unwrap()
            .unwrap();
        {
            let refresh = state.status_snapshots.refresh.lock().unwrap();
            assert!(!refresh.accepting);
            assert!(!refresh.task.as_ref().unwrap().is_finished());
        }
        // This stale reply returns immediately, while the previous task has
        // retired yet is deliberately held before exit. No third RPC may be
        // needed to service this second profile's demand.
        service
            .brain_status_json(request(ToolDeliveryProfile::BoundedMcp))
            .await
            .unwrap();
        assert!(state.status_snapshots.refresh.lock().unwrap().accepting);
        release.send(()).unwrap();
        drain_status_refresh(&state).await;
        assert_eq!(
            state
                .status_snapshots
                .dispatch_attempts
                .load(Ordering::Acquire),
            startup_attempts + 2
        );
        let requested = key(
            &state,
            request(ToolDeliveryProfile::BoundedMcp).extensions(),
            serde_json::json!({}),
        )
        .unwrap();
        let entries = state.status_snapshots.entries.lock().unwrap();
        let captured = entries
            .iter()
            .find(|entry| entry.key == requested)
            .unwrap()
            .observation
            .as_ref()
            .unwrap()
            .captured;
        assert!(
            captured > age,
            "the successor never captured the second request"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_refresh_is_not_retried_back_to_back_for_the_whole_wait() {
        let state = super::super::startup_helper_tests::test_state_with_writer();
        state
            .status_snapshots
            .fail_dispatch
            .store(true, Ordering::Release);
        let started = std::time::Instant::now();
        let response = DaemonService::new(state.clone())
            .brain_status_json(token_request("failing"))
            .await;
        let elapsed = started.elapsed();
        state.shutdown_started.store(true, Ordering::Release);
        drain_status_refresh(&state).await;
        assert_eq!(response.unwrap_err().code(), tonic::Code::Unavailable);
        let attempts = state
            .status_snapshots
            .dispatch_attempts
            .load(Ordering::Acquire);
        assert!(
            (1..=2).contains(&attempts),
            "a failing pass is retried at most once per waiter, saw {attempts} attempts"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "a pass that ended without filling the key returns promptly, took {elapsed:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cached_status_preserves_activity_metrics_and_server_deadline() {
        let state = super::super::startup_helper_tests::test_state_with_writer();
        let Ok(mut state) = Arc::try_unwrap(state) else {
            panic!("one state owner");
        };
        state.server_mode = true;
        state
            .safeguards
            .timeouts
            .insert("brain_status".into(), Duration::from_millis(25));
        let state = Arc::new(state);
        let service = DaemonService::new(state.clone());
        service.prewarm_status_observations().await;
        let requests =
            nestweaver_web::routes::metrics::GRPC_REQUESTS.with_label_values(&["brain_status"]);
        let before = requests.get();
        let _ = tokio::time::timeout(Duration::from_millis(1), state.idle_notify.notified()).await;
        let idle = state.idle_notify.notified();
        tokio::pin!(idle);
        idle.as_mut().enable();
        service
            .brain_status_json(Request::new(JsonRequest {
                args_json: "{}".into(),
            }))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_millis(100), idle)
            .await
            .expect("cache hit records client activity");
        assert!(requests.get() > before);
        assert_eq!(state.active_reads.load(Ordering::Acquire), 0);

        let entries_before = state.status_snapshots.entries.lock().unwrap().len();
        let errors =
            nestweaver_web::routes::metrics::QUERY_ERRORS.with_label_values(&["brain_status"]);
        let errors_before = errors.get();
        let invalid = service
            .brain_status_json(Request::new(JsonRequest {
                args_json: "{".into(),
            }))
            .await;
        assert_eq!(invalid.unwrap_err().code(), tonic::Code::InvalidArgument);
        assert!(requests.get() >= before + 2);
        assert!(errors.get() > errors_before);
        assert_eq!(
            state.status_snapshots.entries.lock().unwrap().len(),
            entries_before,
            "invalid JSON never admits graph work"
        );
        assert_eq!(state.active_reads.load(Ordering::Acquire), 0);

        // Occupy only the refresh lifecycle slot with a store-free pending
        // task, so an unobserved principal must await its observation. The
        // actual request wrapper must impose its configured server deadline.
        *state.status_snapshots.refresh.lock().unwrap() = RefreshTask {
            accepting: true,
            task: Some(tokio::spawn(std::future::pending())),
        };
        let request_state = state.clone();
        let request = tokio::spawn(async move {
            let mut request = Request::new(JsonRequest {
                args_json: "{}".into(),
            });
            request
                .extensions_mut()
                .insert(nestweaver_engine::authz::Identity::Token(
                    "uncaptured".into(),
                ));
            DaemonService::new(request_state)
                .brain_status_json(request)
                .await
        });
        let active = tokio::time::timeout(Duration::from_secs(1), async {
            while state.active_reads.load(Ordering::Acquire) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await;
        let response = request.await.unwrap();
        let pending = state
            .status_snapshots
            .refresh
            .lock()
            .unwrap()
            .task
            .take()
            .unwrap();
        pending.abort();
        let _ = pending.await;
        state.shutdown_started.store(true, Ordering::Release);
        drain_status_refresh(&state).await;
        assert!(
            active.is_ok(),
            "cached request holds read accounting while awaiting observation"
        );
        assert_eq!(response.unwrap_err().code(), tonic::Code::DeadlineExceeded);
        assert_eq!(state.active_reads.load(Ordering::Acquire), 0);
        assert!(requests.get() >= before + 3);
    }
}
