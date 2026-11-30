use super::*;
use crate::{
    frontend::app,
    provider::{
        request::{Epoch, Request as ModelRequest},
        responses::ResponseStream,
    },
    tools::{
        admission::{OperationIds, PreparedBatch},
        registry::{Policy, Registry},
    },
};
use std::{
    io::{Read, Write},
    net::{Shutdown, TcpListener},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

#[allow(dead_code)] // The shared fixture also exposes entry points for M1/M7.
#[path = "../../examples/support/frame_server.rs"]
mod frame_server;

fn protocol_fixture(name: &str) -> std::path::PathBuf {
    std::env::var_os("ANSA_PROTOCOL_FIXTURES")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/fixtures"))
        .join(name)
}
fn transport_fixtures() -> std::path::PathBuf {
    std::env::var_os("ANSA_PARITY_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../tests/parity"))
        .join("fixtures")
}
fn registry() -> (Arc<crate::tools::registry::Snapshot>, Arc<AtomicUsize>) {
    let mut definition = app::pure_tools()
        .unwrap()
        .definition("get_test_value")
        .unwrap()
        .clone();
    let count = Arc::new(AtomicUsize::new(0));
    let executions = count.clone();
    definition.executor = Arc::new(move |_| {
        executions.fetch_add(1, Ordering::SeqCst);
        crate::tools::registry::Outcome::succeeded("{}".into())
    });
    let mut registry = Registry::new();
    registry
        .register_with_policy(
            definition,
            Policy {
                read_only: true,
                ..Default::default()
            },
        )
        .unwrap();
    (registry.snapshot(), count)
}
fn model_request(tools: &crate::tools::registry::Snapshot) -> ModelRequest {
    ModelRequest::new(
        app::binding(),
        Epoch {
            id: "test".into(),
            instructions: "test".into(),
            exact_state: Json::parse("{}").unwrap(),
        },
        tools.advertisement().clone(),
        vec![],
    )
    .unwrap()
}
fn consume_request(socket: &mut std::net::TcpStream) {
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let end = loop {
        let n = socket.read(&mut buffer).unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
        if let Some(i) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
            break i + 4;
        }
        assert!(bytes.len() < 65536);
    };
    let head = std::str::from_utf8(&bytes[..end]).unwrap();
    let size = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|s| s.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    while bytes.len() < end + size {
        let n = socket.read(&mut buffer).unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buffer[..n]);
    }
}
fn h1_peer(listener: TcpListener, case: &str, body: &[u8]) {
    let (mut socket, _) = listener.accept().unwrap();
    consume_request(&mut socket);
    let mime = match case {
        "missing" | "missing-stall" => "",
        "duplicate" => "Content-Type: text/event-stream\r\nContent-Type: text/event-stream\r\n",
        "wrong" => "Content-Type: application/json\r\n",
        _ => "Content-Type: text/event-stream\r\n",
    };
    let status = if case == "unauthorized" { 401 } else { 200 };
    if case == "missing-stall" {
        socket
            .write_all(
                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).as_bytes(),
            )
            .unwrap();
        thread::sleep(Duration::from_millis(600));
        return;
    }
    if case.starts_with("delayed-complete") {
        thread::sleep(Duration::from_millis(300));
    }
    let wire = if case == "trailer" {
        let mut v = format!(
            "HTTP/1.1 200 OK\r\n{mime}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            body.len()
        )
        .into_bytes();
        v.extend_from_slice(body);
        v.extend_from_slice(b"\r\n0\r\nContent-Type: text/event-stream\r\n\r\n");
        v
    } else {
        let mut v = format!(
            "HTTP/1.1 {status} OK\r\n{mime}Content-Length: {}\r\n\r\n",
            body.len()
                + if matches!(case, "truncated" | "unbounded-cancel") {
                    20
                } else {
                    0
                }
        )
        .into_bytes();
        v.extend_from_slice(body);
        v
    };
    let _ = socket.write_all(&wire);
    if case == "unbounded-cancel" {
        // Withhold HTTP EOF after the complete SSE response. Only cancellation
        // should close the exchange without dispatching its tool call.
        assert_eq!(socket.read(&mut [0]).unwrap(), 0);
    }
    let _ = socket.shutdown(Shutdown::Both);
}
fn exercise(case: &str, h2: bool, siwc: bool) -> (Result<()>, usize, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let after_response = (case == "truncated").then(|| listener.try_clone().unwrap());
    let stop = Cancel::default();
    let body = std::fs::read(protocol_fixture("round1.sse")).unwrap();
    let body_length = body.len();
    let server = if h2 {
        listener.set_nonblocking(true).unwrap();
        let fixture = transport_fixtures();
        let server_stop = stop.clone();
        let case = case.to_owned();
        thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                if case.starts_with("h2-connect-reset") {
                    let first = tokio::time::timeout(Duration::from_secs(4), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                    drop(first);
                    if case == "h2-connect-reset-cancel" {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        server_stop.cancel();
                        return;
                    }
                    if case == "h2-connect-reset-deadline" {
                        return;
                    }
                }
                let _ = tokio::time::timeout(
                    Duration::from_secs(4),
                    frame_server::serve_body(listener, &fixture, &case, Bytes::from(body)),
                )
                .await;
            });
        })
    } else {
        let case = case.to_owned();
        thread::spawn(move || h1_peer(listener, &case, &body))
    };
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(rustls::pki_types::CertificateDer::from(
            std::fs::read(transport_fixtures().join("transport/tls/ca.der")).unwrap(),
        ))
        .unwrap();
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let (tools, count) = registry();
    let model = model_request(&tools);
    let value = model.json().unwrap();
    let mut request = responses_request(&value, &Secret::new("synthetic-only".into()));
    match case {
        "delayed-complete" | "unbounded-cancel" => assert!(request.timeout_ms.is_none()),
        "delayed-complete-bounded"
        | "missing-stall"
        | "h2-missing-timeout"
        | "h2-connect-reset-deadline" => {
            request.timeout_ms = Some(200);
        }
        _ => request.timeout_ms = Some(2000),
    }
    let mut decoder = ResponseStream::new_with_callbacks(
        model,
        crate::protocol::sse::Limits::default(),
        None,
        None,
    );
    let mut received = 0;
    let result = perform_route(
        &request,
        &stop,
        Some(&mut |bytes| {
            received += bytes.len();
            decoder.feed(bytes)?;
            if case == "unbounded-cancel" && received == body_length {
                stop.cancel();
            }
            Ok(())
        }),
        format!("{}://localhost:{port}/", if h2 { "https" } else { "http" })
            .parse()
            .unwrap(),
        tls,
        None,
        RoutePolicy {
            local_only: true,
            admission: if siwc {
                StreamAdmission::SiwcResponses(&value)
            } else {
                StreamAdmission::Strict
            },
            mcp: None,
            reuse: None,
            idle: DEFAULT_IDLE,
        },
    )
    .and_then(|_| decoder.finish())
    .and_then(|response| {
        let batch = PreparedBatch::prepare(
            &response,
            tools,
            &mut OperationIds::new("probe", 0).unwrap(),
        )?;
        let _ = batch.execute(false);
        Ok(())
    });
    server.join().unwrap();
    if let Some(listener) = after_response {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "the client reconnected after sending a POST"
        );
    }
    (result, received, count.load(Ordering::SeqCst))
}
#[test]
fn siwc_missing_mime_admits_complete_http1_response() {
    let (result, received, executors) = exercise("missing", false, true);
    assert_eq!(result, Ok(()));
    assert!(received > 0);
    assert_eq!(executors, 1);
}
#[test]
fn siwc_missing_mime_admits_complete_http2_response() {
    let (result, received, executors) = exercise("h2-missing-mime", true, true);
    assert_eq!(result, Ok(()));
    assert!(received > 0);
    assert_eq!(executors, 1);
}
#[test]
fn reconnects_after_tls_disconnect_and_dispatches_the_tool_once() {
    let (result, received, executors) = exercise("h2-connect-reset", true, true);
    assert_eq!(result, Ok(()));
    assert!(received > 0);
    assert_eq!(executors, 1);
}
#[test]
fn reconnect_backoff_respects_cancellation_and_request_deadline() {
    assert_eq!(
        exercise("h2-connect-reset-cancel", true, true),
        (Err("auth_cancelled"), 0, 0)
    );
    assert_eq!(
        exercise("h2-connect-reset-deadline", true, true),
        (Err("http_timeout"), 0, 0)
    );
}
#[test]
fn unbounded_siwc_waits_for_eof_and_still_cancels() {
    let (result, _, executors) = exercise("delayed-complete-bounded", false, true);
    assert_eq!(result, Err("http_timeout"));
    assert_eq!(executors, 0);

    let (result, received, executors) = exercise("delayed-complete", false, true);
    assert_eq!(result, Ok(()));
    assert!(received > 0);
    assert_eq!(executors, 1);

    let (result, received, executors) = exercise("unbounded-cancel", false, true);
    assert_eq!(result, Err("auth_cancelled"));
    assert!(received > 0);
    assert_eq!(executors, 0);
}
#[test]
fn strict_headers_and_failed_eof_never_dispatch() {
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    for (url, method, value, expected) in [
        (
            super::super::http::RESPONSES_ENDPOINT,
            "POST",
            r#"{"stream":true,"store":true}"#,
            "http_request_profile",
        ),
        (
            super::super::http::RESPONSES_ENDPOINT,
            "POST",
            r#"{"stream":false,"store":false}"#,
            "http_request_profile",
        ),
        (
            super::super::http::RESPONSES_ENDPOINT,
            "GET",
            r#"{"stream":true,"store":false}"#,
            "http_endpoint",
        ),
        (
            "https://api.openai.com/v1/other",
            "POST",
            r#"{"stream":true,"store":false}"#,
            "http_endpoint",
        ),
    ] {
        let value = Json::parse(value).unwrap();
        let request = HttpRequest {
            method,
            url,
            content_type: "application/json",
            body: Secret::new(value.dump()),
            bearer: None,
            body_limit: 1024,
            timeout_ms: Some(1),
        };
        let mut called = false;
        let result = perform_route(
            &request,
            &Cancel::default(),
            Some(&mut |_| {
                called = true;
                Ok(())
            }),
            "http://127.0.0.1:1/".parse().unwrap(),
            tls.clone(),
            None,
            RoutePolicy {
                local_only: true,
                admission: StreamAdmission::SiwcResponses(&value),
                mcp: None,
                reuse: None,
                idle: DEFAULT_IDLE,
            },
        );
        assert_eq!(result.err(), Some(expected));
        assert!(!called, "invalid profile reached body delivery");
    }
    for (h2, cases) in [
        (
            false,
            vec![
                "missing",
                "duplicate",
                "wrong",
                "trailer",
                "truncated",
                "unauthorized",
                "missing-stall",
            ],
        ),
        (
            true,
            vec![
                "h2-missing-mime",
                "h2-duplicate-mime",
                "h2-wrong-mime",
                "h2-missing-mime-trailer",
                "h2-reset",
                "h2-missing-timeout",
            ],
        ),
    ] {
        for case in cases {
            for siwc in [false, true] {
                if siwc && matches!(case, "missing" | "h2-missing-mime") {
                    continue;
                }
                let (result, received, executors) = exercise(case, h2, siwc);
                assert!(result.is_err(), "{case} siwc={siwc}");
                if siwc && matches!(case, "missing-stall" | "h2-missing-timeout") {
                    assert_eq!(result, Err("http_timeout"));
                    if h2 {
                        assert_eq!(
                            received,
                            std::fs::read(protocol_fixture("round1.sse")).unwrap().len(),
                            "timeout must follow the complete terminal body"
                        );
                    }
                }
                assert_eq!(executors, 0, "{case}");
            }
        }
    }
    for (h2, case) in [(false, "valid"), (true, "h2-valid")] {
        let (result, _, executors) = exercise(case, h2, false);
        assert_eq!(result, Ok(()));
        assert_eq!(executors, 1);
    }
}

fn loopback_generation(
    uri: &Uri,
    stop: &Cancel,
    idle: Duration,
    sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    loopback_request(
        uri,
        &Json::parse(r#"{"stream":true,"store":false}"#)?,
        stop,
        idle,
        sink,
    )
}

fn loopback_request(
    uri: &Uri,
    value: &Json,
    stop: &Cancel,
    idle: Duration,
    mut sink: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let req = responses_request(value, &Secret::new("synthetic".into()));
    let mut roots = rustls::RootCertStore::empty();
    if uri.scheme_str() == Some("https") {
        roots
            .add(rustls::pki_types::CertificateDer::from(
                std::fs::read(transport_fixtures().join("transport/tls/ca.der")).unwrap(),
            ))
            .unwrap();
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    perform_route(
        &req,
        stop,
        Some(&mut sink),
        uri.clone(),
        tls,
        None,
        RoutePolicy {
            local_only: true,
            admission: StreamAdmission::SiwcResponses(value),
            mcp: None,
            reuse: Some(pool::key(&req, uri, 0, None)),
            idle,
        },
    )
    .map(|_| ())
}

#[test]
fn keepalives_and_partial_events_do_not_refresh_provider_progress() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri = format!("http://{}/v1/responses", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let sse = std::fs::read_to_string(protocol_fixture("round1.sse")).unwrap();
    let (created, rest) = sse.split_once("\n\n").unwrap();
    let (added, rest) = rest.split_once("\n\n").unwrap();
    let parts = [
        ": heartbeat\n\n",
        created,
        "\n\n",
        ": keepalive\n\n",
        added,
        "\n\n",
        rest,
    ];
    let ends: Vec<_> = parts
        .iter()
        .scan(0usize, |end, part| {
            *end += part.len();
            Some(*end)
        })
        .collect();
    let (ack, received) = std::sync::mpsc::sync_channel(1);
    let (stop, clock) = Cancel::default().observe_request();
    thread::scope(|threads| {
        threads.spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            consume_request(&mut socket);
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n",
                parts.iter().map(|p| p.len()).sum::<usize>()
            )
            .unwrap();
            for part in parts {
                socket.write_all(part.as_bytes()).unwrap();
                received.recv_timeout(Duration::from_secs(5)).unwrap();
            }
        });
        let mut stream = ResponseStream::new(model_request(&registry().0), Default::default())
            .with_event_clock(&stop);
        let mut bytes = 0;
        let mut previous = None;
        let mut phase = 0;
        loopback_generation(&uri, &stop, Duration::from_secs(5), |data| {
            assert_eq!(
                clock.borrow().unwrap().last_event,
                previous,
                "raw HTTP data advanced the clock"
            );
            stream.feed(data)?;
            bytes += data.len();
            let current = clock.borrow().unwrap().last_event;
            if bytes == ends[phase] {
                match phase {
                    0 | 1 => assert!(
                        current.is_none(),
                        "reported an event before the first SSE record"
                    ),
                    2 => assert!(current.is_some()),
                    3 | 4 => assert_eq!(
                        current, previous,
                        "heartbeat or partial data reset event age"
                    ),
                    5 => assert!(current.unwrap() > previous.unwrap()),
                    _ => {}
                }
                phase += 1;
                ack.send(()).unwrap();
            }
            previous = current;
            Ok(())
        })
        .unwrap();
        assert_eq!(phase, ends.len());
        assert_eq!(stream.finish().unwrap().calls().len(), 1);
    });
}

#[test]
fn typed_rejection_retries_on_same_connection_without_feeding_error_to_model() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri: Uri = format!("http://{}/", server.local_addr().unwrap())
        .parse()
        .unwrap();
    let peer = thread::spawn(move || {
        let (mut socket, _) = server.accept().unwrap();
        for (status, mime, body) in [
            (
                "503 Unavailable",
                "application/json",
                r#"{"error":{"type":"overloaded_error"}}"#,
            ),
            ("200 OK", "text/event-stream", "answer"),
            ("200 OK", "text/event-stream", "next"),
        ] {
            consume_request(&mut socket);
            write!(
                socket,
                "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let mut body = vec![];
    for _ in 0..2 {
        loopback_generation(&uri, &Cancel::default(), Duration::from_secs(2), |data| {
            body.extend_from_slice(data);
            Ok(())
        })
        .unwrap();
    }
    peer.join().unwrap();
    assert_eq!(body, b"answernext");
}

#[test]
fn slow_progress_extends_idle_deadline_but_silent_header_or_body_times_out() {
    for case in ["progress", "headers", "body"] {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let uri: Uri = format!("http://{}/", server.local_addr().unwrap())
            .parse()
            .unwrap();
        let peer = thread::spawn(move || {
            let (mut socket, _) = server.accept().unwrap();
            consume_request(&mut socket);
            if case != "headers" {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 7\r\n\r\n").unwrap();
            }
            if case == "progress" {
                for _ in 0..7 {
                    thread::sleep(Duration::from_millis(50));
                    socket.write_all(b"x").unwrap();
                }
            } else {
                thread::sleep(Duration::from_millis(350));
            }
        });
        let mut received = vec![];
        let outcome = loopback_generation(
            &uri,
            &Cancel::default(),
            Duration::from_millis(200),
            |data| {
                received.extend_from_slice(data);
                Ok(())
            },
        );
        if case == "progress" {
            assert_eq!(outcome, Ok(()));
            assert_eq!(received, b"xxxxxxx");
        } else {
            assert_eq!(outcome, Err("http_timeout"));
            assert!(received.is_empty());
        }
        peer.join().unwrap();
    }
}

#[test]
fn cancel_interrupts_provider_retry_after_without_a_second_post() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri: Uri = format!("http://{}/", server.local_addr().unwrap())
        .parse()
        .unwrap();
    let stop = Cancel::default();
    let peer_stop = stop.clone();
    let peer = thread::spawn(move || {
        let (mut socket, _) = server.accept().unwrap();
        consume_request(&mut socket);
        let body = r#"{"error":{"code":"rate_limit_exceeded"}}"#;
        write!(socket, "HTTP/1.1 429 Slow down\r\nContent-Type: application/json\r\nRetry-After: 30\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        thread::sleep(Duration::from_millis(100));
        peer_stop.cancel();
        socket.set_nonblocking(true).unwrap();
        assert_eq!(
            socket.peek(&mut [0]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        server.set_nonblocking(true).unwrap();
        assert_eq!(
            server.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    });
    let elapsed = Instant::now();
    assert_eq!(
        loopback_generation(&uri, &stop, Duration::from_secs(2), |_| panic!(
            "rejected body reached sink"
        )),
        Err("auth_cancelled")
    );
    assert!(elapsed.elapsed() < Duration::from_secs(3));
    peer.join().unwrap();
}

#[test]
fn idle_connection_key_partitions_trust_origin_bearer_and_proxy_credentials() {
    let target: Uri = "https://api.openai.com/v1/responses".parse().unwrap();
    let value = Json::parse("{}").unwrap();
    let mut request = responses_request(&value, &Secret::new("account-one".into()));
    let direct = pool::key(&request, &target, 1, None);
    assert_ne!(direct, pool::key(&request, &target, 2, None));
    let other: Uri = "https://other.example/v1/responses".parse().unwrap();
    assert_ne!(direct, pool::key(&request, &other, 1, None));
    request.bearer = Some(Secret::new("account-two".into()));
    assert_ne!(direct, pool::key(&request, &target, 1, None));
    for scheme in ["http", "socks5"] {
        let proxied = |secret: &str| {
            let env = BTreeMap::from([(
                "https_proxy".to_owned(),
                format!("{scheme}://user:{secret}@127.0.0.1:1234"),
            )]);
            let proxy = proxy_for(&target, &env).unwrap().unwrap();
            pool::key(&request, &target, 1, Some(&proxy))
        };
        assert_ne!(proxied("one"), proxied("two"));
        assert_ne!(proxied("one"), pool::key(&request, &target, 1, None));
    }
}

#[test]
fn two_generations_reuse_one_http2_tls_handshake() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri: Uri = format!("https://localhost:{}/", server.local_addr().unwrap().port())
        .parse()
        .unwrap();
    server.set_nonblocking(true).unwrap();
    let peer = thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let listener = tokio::net::TcpListener::from_std(server).unwrap();
                // This server accepts exactly one TLS connection.
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    frame_server::serve_body(
                        listener,
                        &transport_fixtures(),
                        "h2-valid",
                        Bytes::from_static(b"answer"),
                    ),
                )
                .await;
            });
    });
    let mut bytes = vec![];
    for _ in 0..2 {
        loopback_generation(&uri, &Cancel::default(), Duration::from_secs(2), |data| {
            bytes.extend_from_slice(data);
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(bytes, b"answeranswer");
    let req = responses_request(
        &Json::parse("{}").unwrap(),
        &Secret::new("synthetic".into()),
    );
    drop(pool::checkout(Some(pool::key(&req, &uri, 0, None))));
    peer.join().unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn retry_after_429_reports_attempt_on_the_same_jsonl_turn_and_runs_tool_once() {
    use crate::runtime::{
        AgentMode, CommandPayload, EventPayload, Limits, Options as RuntimeOptions, Runtime,
        RuntimeCommand, Submit,
    };
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let uri: Uri = format!("http://{}/", server.local_addr().unwrap())
        .parse()
        .unwrap();
    let peer = thread::spawn(move || {
        let (mut socket, _) = server.accept().unwrap();
        let limited = br#"{"error":{"code":429,"message":"Too many requests"}}"#.as_slice();
        let tools = std::fs::read(protocol_fixture("round1.sse")).unwrap();
        let success = std::fs::read(protocol_fixture("round2.sse")).unwrap();
        let mut first = None;
        for (round, (headers, body)) in [
            (
                "429 Slow down\r\nRetry-After: 1\r\nContent-Type: application/json",
                limited,
            ),
            (
                "200 OK\r\nContent-Type: text/event-stream",
                tools.as_slice(),
            ),
            (
                "200 OK\r\nContent-Type: text/event-stream",
                success.as_slice(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            consume_request(&mut socket);
            if round == 0 {
                first = Some(Instant::now());
            }
            if round == 1 {
                assert!(first.unwrap().elapsed() >= Duration::from_secs(1));
            }
            write!(
                socket,
                "HTTP/1.1 {headers}\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(body).unwrap();
        }
    });
    let (tools, executions) = registry();
    let request = ModelRequest::new(
        app::binding(),
        Epoch {
            id: "epoch".into(),
            instructions: "Answer briefly.".into(),
            exact_state: Json::parse("{}").unwrap(),
        },
        tools.advertisement().clone(),
        vec![],
    )
    .unwrap();
    let mut runtime = Runtime::new(
        "probe".into(),
        request,
        tools,
        Arc::new(move |request, stop, _| {
            let mut stream =
                ResponseStream::new_with_callbacks(request.clone(), Default::default(), None, None);
            loopback_request(
                &uri,
                &request.json()?,
                stop,
                Duration::from_secs(2),
                |data| stream.feed(data),
            )?;
            stream.finish()
        }),
        Limits::default(),
        RuntimeOptions::default(),
    )
    .unwrap();
    runtime.ready().await.unwrap();
    runtime
        .post(RuntimeCommand {
            schema_version: 1,
            session: "probe".into(),
            turn: "turn".into(),
            incarnation: runtime.handle().incarnation().clone(),
            command: "submit".into(),
            payload: CommandPayload::Submit(Submit {
                text: "Complete this turn".into(),
                mode: AgentMode::Basic,
            }),
        })
        .await
        .unwrap();
    runtime.close_input();
    let mut timeline = Vec::new();
    let mut completed = false;
    while let Some(event) = runtime.next_event().await {
        let wire = crate::frontend::jsonl::encode(&event);
        if matches!(
            wire.text_field("type"),
            Ok("provider_retry" | "provider_attempt")
        ) {
            assert_eq!(wire.text_field("turn"), Ok("turn"));
            assert_eq!(wire.usize_field("attempt"), Ok(2));
            timeline.push(wire.text_field("type").unwrap().to_owned());
            if timeline.len() == 1 {
                assert_eq!(wire.usize_field("delay_ms"), Ok(1000));
            }
        }
        if let EventPayload::FrontendSnapshot(view) = event.payload {
            assert_ne!(view.state, "paused");
            completed |= view.state == "completed";
        }
    }
    runtime.join().await.unwrap();
    peer.join().unwrap();
    assert!(completed);
    assert_eq!(executions.load(Ordering::SeqCst), 1);
    assert_eq!(timeline, ["provider_retry", "provider_attempt"]);
}
