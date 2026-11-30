//! Own-profile auth/OIDC. Callers supply an explicit private directory and exchange.
pub mod callback;
pub mod claims;
pub mod dispatch;
pub mod manager;
pub mod pkce;
pub mod registration;
pub mod store_v1;

use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

pub const ISSUER: &str = "https://auth.openai.com";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub type Result<T> = std::result::Result<T, &'static str>;

/// Process-local observations. These timestamps have no meaning after restart.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct RequestTiming {
    pub dispatched: Instant,
    pub last_event: Instant,
    pub sent: bool,
    pub retry: Option<(u32, u64)>,
    pub waiting_to_retry: bool,
}
/// Cancellation and optional transport observations for one generation attempt.
#[derive(Clone, Default)]
pub struct Cancel(Arc<CancelState>);
#[derive(Default)]
struct CancelState {
    cancelled: AtomicBool,
    request: Option<tokio::sync::watch::Sender<Option<RequestTiming>>>,
    wake: Condvar,
    mutex: Mutex<()>,
    parent: Option<Cancel>,
    second_parent: Option<Cancel>,
}
impl Cancel {
    pub(crate) fn observe_request(
        &self,
    ) -> (Self, tokio::sync::watch::Receiver<Option<RequestTiming>>) {
        let (request, activity) = tokio::sync::watch::channel(None);
        let stop = Self(Arc::new(CancelState {
            parent: Some(self.clone()),
            request: Some(request),
            ..Default::default()
        }));
        (stop, activity)
    }
    pub fn request_dispatched(&self) {
        if let Some(request) = &self.0.request {
            let now = Instant::now();
            request.send_modify(|state| {
                let previous = *state;
                *state = Some(RequestTiming {
                    dispatched: now,
                    last_event: now,
                    sent: previous.is_some_and(|r| r.sent),
                    retry: previous.and_then(|r| r.retry),
                    waiting_to_retry: false,
                });
            });
        }
    }
    pub fn request_retry(&self, attempt: u32, delay_ms: u64) {
        crate::benchmark_trace::provider_retry(attempt, delay_ms);
        if let Some(request) = &self.0.request {
            let now = Instant::now();
            request.send_modify(|state| {
                let timing = state.get_or_insert(RequestTiming {
                    dispatched: now,
                    last_event: now,
                    sent: false,
                    retry: None,
                    waiting_to_retry: false,
                });
                timing.retry = Some((attempt, delay_ms));
                timing.last_event = now;
                timing.waiting_to_retry = true;
            });
        }
    }
    pub fn request_sent(&self) {
        if let Some(request) = &self.0.request {
            request.send_if_modified(|state| {
                if let Some(timing) = state {
                    timing.sent = true;
                    timing.last_event = Instant::now();
                    return true;
                }
                false
            });
        }
    }
    pub fn request_event(&self) {
        if let Some(request) = &self.0.request {
            // Readers sample the current timestamp once per display tick. Body chunks
            // do not schedule snapshots or duplicate provider output.
            request.send_if_modified(|state| {
                if let Some(timing) = state {
                    timing.last_event = Instant::now();
                }
                false
            });
        }
    }
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        self.0.wake.notify_all();
    }
    pub fn cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
            || self.0.parent.as_ref().is_some_and(Cancel::cancelled)
            || self.0.second_parent.as_ref().is_some_and(Cancel::cancelled)
    }
    pub(crate) fn without_request_observer(&self) -> Self {
        Self(Arc::new(CancelState {
            parent: Some(self.clone()),
            ..Default::default()
        }))
    }
    pub(crate) fn linked(parent: &Cancel) -> Self {
        Self(Arc::new(CancelState {
            parent: Some(parent.clone()),
            request: parent.0.request.clone(),
            ..CancelState::default()
        }))
    }
    pub(crate) fn combined(first: &Cancel, second: &Cancel) -> Self {
        Self(Arc::new(CancelState {
            parent: Some(first.clone()),
            request: first.0.request.clone().or_else(|| second.0.request.clone()),
            second_parent: Some(second.clone()),
            ..CancelState::default()
        }))
    }
    pub fn check(&self) -> Result<()> {
        if self.cancelled() {
            Err("auth_cancelled")
        } else {
            Ok(())
        }
    }
    pub(crate) fn wait(&self, duration: Duration) {
        let lock = self.0.mutex.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .0
            .wake
            .wait_timeout_while(lock, duration, |_| !self.cancelled());
    }
}

/// Debug intentionally excludes bearer, code, refresh and ID token contents.
#[derive(Clone)]
pub struct Secret(String);
impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}
pub(crate) fn number(value: u64) -> crate::protocol::json::Json {
    crate::protocol::json::Json::parse(&value.to_string()).expect("u64 is bounded JSON")
}
pub(crate) fn boolean(value: bool) -> crate::protocol::json::Json {
    crate::protocol::json::Json::parse(if value { "true" } else { "false" }).expect("boolean JSON")
}
