//! A POST may be repeated only after a complete, typed provider rejection.
//! Broken connections and SSE streams never enter this policy.
use hyper::HeaderMap;
use std::time::{Duration, SystemTime};

pub(super) fn delay(
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
    attempt: usize,
) -> Option<Duration> {
    // Two short retries recover brief load spikes and bound repeated provider load.
    let backoff = *[Duration::from_millis(250), Duration::from_secs(1)].get(attempt)?;
    let mut types = headers.get_all("content-type").iter();
    let mime = types.next()?.to_str().ok()?.split(';').next()?.trim();
    if !mime.eq_ignore_ascii_case("application/json") || types.next().is_some() {
        return None;
    }
    let body = crate::protocol::json::Json::parse_with_limits(
        std::str::from_utf8(body).ok()?,
        16 * 1024,
        32,
        4096,
    )
    .ok()?;
    let error = body.field("error").ok()?;
    let mut transient = false;
    for code in ["code", "type"]
        .into_iter()
        .filter_map(|key| error.text_field(key).ok())
    {
        match (status, code) {
            (429, "rate_limit_exceeded" | "rate_limit_error" | "rate_limited")
            | (
                503,
                "overloaded_error"
                | "overloaded"
                | "server_overloaded"
                | "model_overloaded"
                | "service_unavailable",
            ) => transient = true,
            // Some providers put a resource type next to a specific code.
            (429, "requests" | "tokens") | (503, "server_error") => {}
            // Unrecognized quota, billing and policy combinations stay terminal.
            _ => return None,
        }
    }
    if !transient {
        return None;
    }
    let mut hints = headers.get_all("retry-after").iter();
    let hint = match hints.next() {
        None => Duration::ZERO,
        Some(v) => {
            let hint = v.to_str().ok()?.trim();
            if hint.bytes().all(|b| b.is_ascii_digit()) {
                Duration::from_secs(hint.parse().ok()?)
            } else {
                let at = chrono::DateTime::parse_from_rfc2822(hint).ok()?.timestamp();
                let epoch =
                    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(at.try_into().ok()?))?;
                epoch.duration_since(SystemTime::now()).unwrap_or_default()
            }
        }
    };
    // Do not shorten a provider's requested wait. Longer cooldowns remain
    // visible as the original provider error for an explicit later retry.
    (hints.next().is_none() && hint <= Duration::from_secs(60)).then_some(hint.max(backoff))
}
#[cfg(test)]
mod tests {
    use super::*;
    use hyper::header::HeaderValue;

    #[test]
    fn accepts_only_bounded_retry_after_for_an_explicit_rejection() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "content-type",
            HeaderValue::from_static("application/json; charset=UTF-8"),
        );
        let limited = br#"{"error":{"code":"rate_limit_exceeded"}}"#;
        let overloaded = br#"{"error":{"type":"overloaded_error"}}"#;
        assert_eq!(
            delay(429, &headers, limited, 0),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            delay(503, &headers, overloaded, 1),
            Some(Duration::from_secs(1))
        );
        assert_eq!(delay(503, &headers, overloaded, 2), None);
        for body in [
            br#"{"error":{"code":"insufficient_quota", "type":"rate_limit_error"}}"#.as_slice(),
            br#"{"error":{"code":"insufficient_quota", "code":"rate_limit_exceeded"}}"#,
            br#"{"error":{"code":429}}"#,
        ] {
            assert_eq!(delay(429, &headers, body, 0), None);
        }
        assert_eq!(delay(401, &headers, limited, 0), None);
        for hint in ["3", "Thu, 01 Jan 1970 00:00:00 GMT", "61", "nonsense"] {
            headers.insert("retry-after", HeaderValue::from_str(hint).unwrap());
            let want = match hint {
                "3" => Some(Duration::from_secs(3)),
                "Thu, 01 Jan 1970 00:00:00 GMT" => Some(Duration::from_millis(250)),
                _ => None,
            };
            assert_eq!(delay(429, &headers, limited, 0), want, "{hint}");
        }
        headers.insert("retry-after", HeaderValue::from_static("3"));
        headers.append("retry-after", HeaderValue::from_static("5"));
        assert_eq!(delay(429, &headers, limited, 0), None);
    }
}
