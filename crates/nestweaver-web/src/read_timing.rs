use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::response::Response;

use crate::error::ApiError;
use crate::rank_events::with_rank_event;
use crate::state::AppState;

const TARGET: &str = "nestweaver_web::read_timing";
static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Opt-in local diagnostics. Span fields are limited to a fixed route name
/// and a process-local sequence; events never need a seed, path or payload.
#[derive(Clone)]
pub(crate) struct ReadTiming {
    span: tracing::Span,
    started: Option<Instant>,
    deadline: Option<Instant>,
}

impl ReadTiming {
    pub(crate) fn new(route: &'static str) -> Self {
        let span = tracing::debug_span!(
            target: TARGET,
            "web_graph_read",
            route,
            request_id = NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
        );
        Self {
            started: (!span.is_disabled()).then(Instant::now),
            span,
            deadline: None,
        }
    }

    pub(crate) fn within_budget(&self, deadline: Instant) -> Self {
        Self {
            deadline: Some(deadline),
            ..self.clone()
        }
    }

    /// Span entry is always synchronous, so request metadata cannot bleed
    /// into a different task while an async handler is suspended.
    pub(crate) fn measure<T>(&self, phase: &'static str, operation: impl FnOnce() -> T) -> T {
        let Some(request_started) = self.started else {
            return operation();
        };
        self.span.in_scope(|| {
            let started = Instant::now();
            let result = operation();
            let ended = Instant::now();
            tracing::debug!(
                target: TARGET,
                phase,
                elapsed_ms = ended.duration_since(started).as_secs_f64() * 1000.0,
                request_ms = ended.duration_since(request_started).as_secs_f64() * 1000.0,
                budget_remaining_ms = self.deadline.map(|deadline| {
                    deadline.saturating_duration_since(ended).as_secs_f64() * 1000.0
                }),
                "web graph read phase",
            );
            result
        })
    }

    pub(crate) async fn blocking<T, F>(
        &self,
        state: &Arc<AppState>,
        operation: F,
    ) -> Result<T, ApiError>
    where
        F: FnOnce(&Self) -> Result<T, ApiError> + Send + 'static,
        T: Send + 'static,
    {
        let timing = self.clone();
        let queued = timing.started.map(|_| Instant::now());
        with_rank_event(state, move || {
            timing.span.in_scope(|| {
                if let Some(queued) = queued {
                    tracing::debug!(
                        target: TARGET,
                        phase = "blocking_queue",
                        elapsed_ms = queued.elapsed().as_secs_f64() * 1000.0,
                        "web graph read phase",
                    );
                }
                operation(&timing)
            })
        })
        .await
    }

    pub(crate) fn finish(&self, result: Result<Response, ApiError>) -> Result<Response, ApiError> {
        if let Some(started) = self.started {
            let status = match &result {
                Ok(response) => response.status(),
                Err(error) => error.status,
            };
            tracing::debug!(
                target: TARGET,
                parent: &self.span,
                status = status.as_u16(),
                request_ms = started.elapsed().as_secs_f64() * 1000.0,
                "web graph read complete",
            );
        }
        result
    }
}
