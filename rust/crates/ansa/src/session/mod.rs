//! Canonical append-only session v1. No executor or runtime bootstrap.
mod active_context;
pub(crate) mod agent_writes;
pub mod catalog;
pub mod codec_v1;
pub(crate) mod evidence;
pub mod journal_v1;
mod request_delta;
pub(crate) mod search;
pub mod state;
pub mod store;
pub mod summary;
pub mod timeline;
pub mod transcript;
pub type Result<T> = std::result::Result<T, &'static str>;
pub(crate) fn need(value: bool, code: &'static str) -> Result<()> {
    if value { Ok(()) } else { Err(code) }
}
pub(crate) fn num(value: usize) -> Result<crate::protocol::json::Json> {
    crate::protocol::json::Json::parse(&value.to_string())
}
