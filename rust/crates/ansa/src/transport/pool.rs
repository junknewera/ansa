//! Idle connections only. A checked-out sender has exactly one request owner.
use crate::auth::{Result, manager::HttpRequest};
use http_body_util::Full;
use hyper::{
    Request, Response, Uri,
    body::{Bytes, Incoming},
    client::conn::{http1, http2},
};
use hyper_util::client::proxy::matcher::Intercept;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
pub(super) type Key = [u8; 32];

pub(super) fn key(request: &HttpRequest, uri: &Uri, trust: u64, proxy: Option<&Intercept>) -> Key {
    use ring::digest::{Context, SHA256};
    let mut hash = Context::new(&SHA256);
    let mut field = |bytes: &[u8]| {
        hash.update(&bytes.len().to_be_bytes());
        hash.update(bytes);
    };
    field(uri.scheme_str().unwrap_or_default().as_bytes());
    field(uri.authority().map_or("", |a| a.as_str()).as_bytes());
    field(&trust.to_be_bytes());
    // HTTP/1 wire limits belong to the connection's counter.
    field(&request.body_limit.to_be_bytes());
    field(
        request
            .bearer
            .as_ref()
            .map_or("", |token| token.expose())
            .as_bytes(),
    );
    if let Some(proxy) = proxy {
        field(proxy.uri().to_string().as_bytes());
        field(proxy.basic_auth().map_or(&[][..], |v| v.as_bytes()));
        if let Some((user, secret)) = proxy.raw_auth() {
            field(user.as_bytes());
            field(secret.as_bytes());
        }
    }
    hash.finish()
        .as_ref()
        .try_into()
        .expect("SHA256 is 32 bytes")
}

pub(super) enum Sender {
    Http1(http1::SendRequest<Full<Bytes>>),
    Http2(http2::SendRequest<Full<Bytes>>),
}
pub(super) struct Channel {
    pub sender: Sender,
    pub wire: Arc<AtomicUsize>,
    pub driver: tokio::task::JoinHandle<()>,
}
impl Channel {
    pub fn h2(&self) -> bool {
        matches!(self.sender, Sender::Http2(_))
    }
    pub async fn ready(&mut self) -> bool {
        match &mut self.sender {
            Sender::Http1(s) => s.ready().await,
            Sender::Http2(s) => s.ready().await,
        }
        .is_ok()
    }
    pub async fn send(&mut self, req: Request<Full<Bytes>>) -> Result<Response<Incoming>> {
        match &mut self.sender {
            Sender::Http1(s) => s.try_send_request(req).await,
            Sender::Http2(s) => s.try_send_request(req).await,
        }
        .map_err(|mut error| {
            // Hyper only returns the message if it was never serialized.
            if error.take_message().is_some() {
                "http_request_not_sent"
            } else {
                "http_transfer"
            }
        })
    }
}
impl Drop for Channel {
    fn drop(&mut self) {
        self.driver.abort();
    }
}
struct Idle {
    key: Key,
    at: Instant,
    channel: Channel,
}
// Bound retained descriptors for inactive accounts/proxies. Only the eight
// most recent connections can be reused, and only within one minute of EOF.
const MAX_IDLE: usize = 8;
const IDLE_TTL: Duration = Duration::from_secs(60);
static POOL: Mutex<VecDeque<Idle>> = Mutex::new(VecDeque::new());
pub(super) fn checkout(key: Option<Key>) -> Option<Channel> {
    let key = key?;
    let mut pool = POOL.lock().ok()?;
    pool.retain(|idle| idle.at.elapsed() < IDLE_TTL && !idle.channel.driver.is_finished());
    let i = pool.iter().rposition(|idle| idle.key == key)?;
    Some(pool.remove(i)?.channel)
}
pub(super) fn checkin(key: Option<Key>, channel: Channel) {
    if let Some(key) = key
        && !channel.driver.is_finished()
        && let Ok(mut pool) = POOL.lock()
    {
        channel.wire.store(0, Ordering::Relaxed);
        if pool.len() == MAX_IDLE {
            pool.pop_front();
        }
        pool.push_back(Idle {
            key,
            at: Instant::now(),
            channel,
        });
    }
}
pub(super) fn reactor() -> Result<&'static tokio::runtime::Runtime> {
    static REACTOR: OnceLock<std::io::Result<tokio::runtime::Runtime>> = OnceLock::new();
    REACTOR
        .get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("ansa-http")
                .enable_all()
                .build()?;
            runtime.spawn(async {
                loop {
                    tokio::time::sleep(IDLE_TTL).await;
                    if let Ok(mut connections) = POOL.lock() {
                        connections.retain(|entry| {
                            entry.at.elapsed() < IDLE_TTL && !entry.channel.driver.is_finished()
                        });
                    }
                }
            });
            Ok(runtime)
        })
        .as_ref()
        .map_err(|_| "http_runtime")
}
