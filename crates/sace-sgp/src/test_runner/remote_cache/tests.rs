use super::{
    DEFAULT_REMOTE_CACHE_TIMEOUT_MS, MAX_REMOTE_CACHE_TIMEOUT_MS, MAX_REMOTE_RESPONSE_BYTES,
    MIN_REMOTE_CACHE_TIMEOUT_MS, RemoteTestCacheClient, RemoteTestCacheConfig, is_valid_cache_key,
};
use sace_engine::CachedTestResult;
use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

fn sample_entry(exit_code: i32, stdout: &str) -> CachedTestResult {
    CachedTestResult {
        exit_code,
        stdout_tail: stdout.to_owned(),
        stderr_tail: String::new(),
        duration_ms: 17,
        created_at: 10_000,
        last_used_at: 10_000,
    }
}

fn read_http_request(
    stream: &mut TcpStream,
) -> (String, String, BTreeMap<String, String>, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp).expect("read request");
        assert!(n > 0, "unexpected EOF in request");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let header_text = String::from_utf8(buf[..header_end].to_vec()).expect("utf8 headers");
    let mut body = buf[header_end + 4..].to_vec();
    let mut lines = header_text.split("\r\n");
    let req_line = lines.next().expect("request line");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().expect("method").to_owned();
    let path = parts.next().expect("path").to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    while body.len() < content_len {
        let n = stream.read(&mut tmp).expect("read request body");
        assert!(n > 0, "unexpected EOF reading body");
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    (method, path, headers, body)
}

#[test]
fn remote_cache_get_put_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let store: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let store_srv = Arc::clone(&store);

    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept");
            let (method, path, headers, body) = read_http_request(&mut stream);
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer sace-secret-token")
            );
            match method.as_str() {
                "PUT" => {
                    store_srv.lock().expect("lock").insert(path, body);
                    stream
                        .write_all(
                            b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .expect("write 201");
                }
                "GET" => {
                    let maybe = store_srv.lock().expect("lock").get(&path).cloned();
                    if let Some(payload) = maybe {
                        let resp_hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        stream
                            .write_all(resp_hdr.as_bytes())
                            .expect("write 200 hdr");
                        stream.write_all(&payload).expect("write 200 body");
                    } else {
                        stream
                            .write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .expect("write 404");
                    }
                }
                other => panic!("unexpected method {other}"),
            }
        }
    });

    let client = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}/cache/"),
        bearer_token: Some("sace-secret-token".to_owned()),
        read_only: false,
        timeout_ms: 2_000,
    })
    .expect("valid client");

    let dbg = format!("{client:?}");
    assert!(!dbg.contains("sace-secret-token"));
    assert!(dbg.contains("<redacted>"));

    let key = "0123456789abcdef_dead-BEEF";
    let entry = sample_entry(0, "all tests passed\n");

    assert_eq!(client.get(key), None);
    assert!(!client.put(key, &sample_entry(1, "failed\n")));
    assert!(client.put(key, &entry));
    assert_eq!(client.get(key), Some(entry));

    server.join().expect("server thread");
    assert!(
        store
            .lock()
            .expect("lock")
            .contains_key(&format!("/cache/{key}"))
    );
}

#[test]
fn remote_cache_read_only_never_sends_put() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");

    let client = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}/cache"),
        bearer_token: Some("token-present".to_owned()),
        read_only: true,
        timeout_ms: 1_000,
    })
    .expect("valid client");

    assert!(client.is_read_only());
    assert!(!client.put("abcdef0123", &sample_entry(0, "ok\n")));

    let accept_res = listener.accept();
    assert!(
        matches!(accept_res, Err(ref e) if e.kind() == ErrorKind::WouldBlock),
        "read-only put must never open a TCP socket, got: {accept_res:?}"
    );
}

#[test]
fn remote_cache_rejects_poisoned_nonzero_exit_code() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let _ = read_http_request(&mut stream);
        let poisoned =
            serde_json::to_vec(&sample_entry(1, "poisoned failure\n")).expect("serialize");
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            poisoned.len()
        );
        stream.write_all(resp.as_bytes()).expect("write hdr");
        stream.write_all(&poisoned).expect("write body");
    });

    let client = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}"),
        bearer_token: None,
        read_only: true,
        timeout_ms: 2_000,
    })
    .expect("valid client");

    assert_eq!(client.get("deadbeef42"), None);
    server.join().expect("server thread");
}

#[test]
fn remote_cache_fails_open_on_500_and_unreachable_server() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");

    let server = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom",
                )
                .expect("write 500");
        }
    });

    let client_500 = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}/cache"),
        bearer_token: Some("tok".to_owned()),
        read_only: false,
        timeout_ms: 1_000,
    })
    .expect("valid client");

    assert_eq!(client_500.get("abcdef01"), None);
    assert!(!client_500.put("abcdef01", &sample_entry(0, "ok\n")));
    server.join().expect("server thread");

    let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind temp");
    let dead_addr = closed_listener.local_addr().expect("dead addr");
    drop(closed_listener);

    let client_dead = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{dead_addr}/cache"),
        bearer_token: Some("tok".to_owned()),
        read_only: false,
        timeout_ms: 250,
    })
    .expect("valid client");

    assert_eq!(client_dead.get("abcdef01"), None);
    assert!(!client_dead.put("abcdef01", &sample_entry(0, "ok\n")));
}

#[test]
fn remote_cache_rejects_invalid_keys_and_crlf_injection() {
    for bad_url in [
        "",
        "https://cache.example.com",
        "ftp://cache.example.com",
        "http://",
        "http://127.0.0.1:0/cache",
        "http://user:pass@127.0.0.1:8080/cache",
        "http://127.0.0.1:8080/cache?x=1",
        "http://127.0.0.1:8080/cache#frag",
        "http://127.0.0.1:8080/cache\r\nX-Injected: 1",
        "http://127.0.0.1:8080/a/../b",
    ] {
        let err = RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: bad_url.to_owned(),
            bearer_token: None,
            read_only: true,
            timeout_ms: 2_000,
        });
        assert!(err.is_err(), "expected invalid URL to fail: {bad_url:?}");
    }

    for bad_token in [
        "",
        "abc\r\nX-Evil: 1",
        "abc\ndef",
        "abc\rdef",
        "tok with space",
        "tok\ttab",
    ] {
        let err = RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: "http://127.0.0.1:8080".to_owned(),
            bearer_token: Some(bad_token.to_owned()),
            read_only: false,
            timeout_ms: 2_000,
        });
        assert!(
            err.is_err(),
            "expected invalid bearer token to fail: {bad_token:?}"
        );
    }

    assert!(is_valid_cache_key("0123456789abcdefABCDEF_-"));
    assert!(is_valid_cache_key(&"a".repeat(128)));

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    listener.set_nonblocking(true).expect("nonblocking");

    let client = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}/cache"),
        bearer_token: Some("tok".to_owned()),
        read_only: false,
        timeout_ms: 1_000,
    })
    .expect("valid client");

    let too_long = "f".repeat(129);
    let invalid_keys = [
        "",
        "abc\r\nX-Injected: 1",
        "abc\ndef",
        "../etc/passwd",
        "foo/bar",
        "abc?foo=bar",
        "abc def",
        "abc%20def",
        "not-hex-g",
        too_long.as_str(),
    ];
    let passing = sample_entry(0, "ok\n");
    for bad_key in invalid_keys {
        assert!(!is_valid_cache_key(bad_key), "should reject {bad_key:?}");
        assert_eq!(client.get(bad_key), None);
        assert!(!client.put(bad_key, &passing));
    }

    let accept_res = listener.accept();
    assert!(
        matches!(accept_res, Err(ref e) if e.kind() == ErrorKind::WouldBlock),
        "invalid keys must never touch the network, got: {accept_res:?}"
    );
}

#[test]
fn remote_cache_decodes_chunked_response_and_rejects_oversized_body() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let expected = sample_entry(0, "chunked ok\n");
    let expected_json = serde_json::to_vec(&expected).expect("serialize");

    let server = thread::spawn(move || {
        let (mut s1, _) = listener.accept().expect("accept 1");
        let _ = read_http_request(&mut s1);
        let mid = expected_json.len() / 2;
        let c1 = &expected_json[..mid];
        let c2 = &expected_json[mid..];
        s1.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
            .expect("hdr 1");
        write!(s1, "{:x}\r\n", c1.len()).expect("c1 len");
        s1.write_all(c1).expect("c1");
        s1.write_all(b"\r\n").expect("c1 crlf");
        write!(s1, "{:x}\r\n", c2.len()).expect("c2 len");
        s1.write_all(c2).expect("c2");
        s1.write_all(b"\r\n0\r\n\r\n").expect("end chunk");

        let (mut s2, _) = listener.accept().expect("accept 2");
        let _ = read_http_request(&mut s2);
        let over = MAX_REMOTE_RESPONSE_BYTES + 1;
        let resp =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {over}\r\nConnection: close\r\n\r\n");
        let _ = s2.write_all(resp.as_bytes());
    });

    let client = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}"),
        bearer_token: None,
        read_only: true,
        timeout_ms: 2_000,
    })
    .expect("valid client");

    assert_eq!(client.get("cafe01"), Some(expected));
    assert_eq!(client.get("cafe02"), None);
    server.join().expect("server thread");
}

#[test]
fn remote_cache_from_env_defaults_and_clamping() {
    assert_eq!(RemoteTestCacheConfig::from_env_with(|_| None), None);

    let cfg_no_token = RemoteTestCacheConfig::from_env_with(|k| match k {
        "SACE_CACHE_URL" => Some("http://127.0.0.1:9000/cache".to_owned()),
        _ => None,
    })
    .expect("config");
    assert!(cfg_no_token.read_only);
    assert_eq!(cfg_no_token.timeout_ms, DEFAULT_REMOTE_CACHE_TIMEOUT_MS);

    let read_write_cfg = RemoteTestCacheConfig::from_env_with(|k| match k {
        "SACE_CACHE_URL" => Some("http://127.0.0.1:9000".to_owned()),
        "SACE_CACHE_TOKEN" => Some("my-tok".to_owned()),
        "SACE_CACHE_TIMEOUT_MS" => Some("5".to_owned()),
        _ => None,
    })
    .expect("config");
    assert!(!read_write_cfg.read_only);
    assert_eq!(read_write_cfg.timeout_ms, MIN_REMOTE_CACHE_TIMEOUT_MS);

    let forced_readonly_cfg = RemoteTestCacheConfig::from_env_with(|k| match k {
        "SACE_CACHE_URL" => Some("http://127.0.0.1:9000".to_owned()),
        "SACE_CACHE_TOKEN" => Some("my-tok".to_owned()),
        "SACE_CACHE_READONLY" => Some("TRUE".to_owned()),
        "SACE_CACHE_TIMEOUT_MS" => Some("999999".to_owned()),
        _ => None,
    })
    .expect("config");
    assert!(forced_readonly_cfg.read_only);
    assert_eq!(forced_readonly_cfg.timeout_ms, MAX_REMOTE_CACHE_TIMEOUT_MS);
}

#[test]
fn prepared_test_run_hits_l2_without_spawning_subprocess_and_backfills_l1() {
    use crate::test_runner::{
        InFlightTestCoalescer, Materialization, RunTarget, TestCacheCodec, TestRunSpec,
        prepare_tests,
    };
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_model::Snapshot;
    use std::collections::BTreeSet;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let expected = CachedTestResult {
        exit_code: 0,
        stdout_tail: "l2-hit-output\n".to_owned(),
        stderr_tail: String::new(),
        duration_ms: 412,
        created_at: 10_000,
        last_used_at: 10_000,
    };
    let payload = serde_json::to_vec(&expected).expect("serialize");

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let (method, path, _, _) = read_http_request(&mut stream);
        assert_eq!(method, "GET");
        assert_eq!(path, "/cache/deadbeef01");
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(hdr.as_bytes()).expect("write hdr");
        stream.write_all(&payload).expect("write body");
    });

    let client = Arc::new(
        RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: format!("http://{addr}/cache"),
            bearer_token: None,
            read_only: true,
            timeout_ms: 2_000,
        })
        .expect("valid client"),
    );

    let mut store = MemoryStore::default();
    let adapter = sace_adapter_text::TextAdapter::from_spec("**").expect("text adapter");
    let plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
    let spec = TestRunSpec::new(
        "/nonexistent-sace-l2-sentinel-bin",
        Vec::new(),
        Some(5_000),
        None,
    );
    let coalescer = InFlightTestCoalescer::new();
    let run = prepare_tests(&mut store, None, RunTarget::Staged { tx_id: 1, plan }, spec)
        .expect("prepare_tests")
        .with_cache_key(Some("deadbeef01".to_owned()))
        .with_coalescer(Some(coalescer.clone()))
        .with_remote_cache(Some(client));

    let report = run
        .run(&adapter)
        .expect("L2 hit must skip nonexistent binary");
    server.join().expect("server thread");

    assert!(report.passed);
    assert!(report.cached);
    assert_eq!(report.exit_code, Some(0));
    assert_eq!(report.projection_mode, "remote_cached");
    assert_eq!(report.stdout, "l2-hit-output\n");
    assert_eq!(report.original_duration_ms, Some(412));
    assert_eq!(coalescer.in_flight_count(), 0);

    // Phase C backfills L1 via both TestCacheCodec::store_report and store_json_result.
    TestCacheCodec::store_report(&mut store, "deadbeef01", &report, 50_000);
    let backfilled = store
        .get_cached_test_result("deadbeef01")
        .expect("read L1")
        .expect("L1 must be backfilled from L2 hit");
    assert_eq!(backfilled.exit_code, 0);
    assert_eq!(backfilled.stdout_tail, "l2-hit-output\n");
    assert_eq!(backfilled.duration_ms, 412);

    let mut store_json = MemoryStore::default();
    let report_json = serde_json::to_value(&report).expect("serialize report");
    TestCacheCodec::store_json_result(&mut store_json, "deadbeef01", &report_json, 60_000);
    let backfilled_json = store_json
        .get_cached_test_result("deadbeef01")
        .expect("read L1 json")
        .expect("L1 must be backfilled via store_json_result");
    assert_eq!(backfilled_json.duration_ms, 412);

    // Phase A L1 hits (projection_mode == "cached") are still skipped by Phase C.
    let mut store_l1_skip = MemoryStore::default();
    let l1_report = TestCacheCodec::report_from_entry(&expected, "snap".to_owned(), Some(1), 1);
    TestCacheCodec::store_report(&mut store_l1_skip, "deadbeef01", &l1_report, 70_000);
    assert!(
        store_l1_skip
            .get_cached_test_result("deadbeef01")
            .expect("read L1 skip")
            .is_none()
    );
}

#[test]
fn prepared_test_run_read_only_skips_l2_put_on_local_pass() {
    use crate::test_runner::{Materialization, RunTarget, TestRunSpec, prepare_tests};
    use sace_engine::MemoryStore;
    use sace_model::Snapshot;
    use std::collections::BTreeSet;

    let adapter = sace_adapter_text::TextAdapter::from_spec("**").expect("text adapter");
    let (pass_cmd, pass_args): (&str, Vec<String>) = if cfg!(windows) {
        ("cmd", vec!["/C".to_owned(), "echo local-ok".to_owned()])
    } else {
        (
            "sh",
            vec!["-c".to_owned(), "printf 'local-ok\\n'".to_owned()],
        )
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ro");
    let addr = listener.local_addr().expect("ro addr");
    let listener_srv = listener.try_clone().expect("clone ro listener");
    let server = thread::spawn(move || {
        let (mut stream, _) = listener_srv.accept().expect("accept ro GET");
        let (method, path, _, _) = read_http_request(&mut stream);
        assert_eq!((method.as_str(), path.as_str()), ("GET", "/cache/abcd01"));
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("write 404");
    });

    let client = Arc::new(
        RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: format!("http://{addr}/cache"),
            bearer_token: Some("tok".to_owned()),
            read_only: true,
            timeout_ms: 2_000,
        })
        .expect("ro client"),
    );
    let mut store = MemoryStore::default();
    let run = prepare_tests(
        &mut store,
        None,
        RunTarget::Staged {
            tx_id: 1,
            plan: Materialization::full(Snapshot::default(), &BTreeSet::new()),
        },
        TestRunSpec::new(pass_cmd, pass_args, Some(5_000), None),
    )
    .expect("prepare ro")
    .with_cache_key(Some("abcd01".to_owned()))
    .with_remote_cache(Some(client));

    let report = run.run(&adapter).expect("run ro");
    server.join().expect("ro server");
    assert!(report.passed);
    assert!(!report.cached);
    listener.set_nonblocking(true).expect("nonblocking ro");
    assert!(
        matches!(listener.accept(), Err(ref e) if e.kind() == ErrorKind::WouldBlock),
        "read_only client must never issue an L2 PUT"
    );
}

#[test]
fn prepared_test_run_writable_uploads_pass_and_skips_failure() {
    use crate::test_runner::{Materialization, RunTarget, TestRunSpec, prepare_tests};
    use sace_engine::MemoryStore;
    use sace_model::Snapshot;
    use std::collections::BTreeSet;

    let adapter = sace_adapter_text::TextAdapter::from_spec("**").expect("text adapter");
    let (pass_cmd, pass_args): (&str, Vec<String>) = if cfg!(windows) {
        ("cmd", vec!["/C".to_owned(), "echo local-ok".to_owned()])
    } else {
        (
            "sh",
            vec!["-c".to_owned(), "printf 'local-ok\\n'".to_owned()],
        )
    };
    let (fail_cmd, fail_args): (&str, Vec<String>) = if cfg!(windows) {
        ("cmd", vec!["/C".to_owned(), "exit 1".to_owned()])
    } else {
        ("sh", vec!["-c".to_owned(), "exit 1".to_owned()])
    };

    let rw_listener = TcpListener::bind("127.0.0.1:0").expect("bind rw");
    let rw_addr = rw_listener.local_addr().expect("rw addr");
    let rw_server = thread::spawn(move || {
        let (mut s1, _) = rw_listener.accept().expect("accept rw GET");
        let (m1, p1, _, _) = read_http_request(&mut s1);
        assert_eq!((m1.as_str(), p1.as_str()), ("GET", "/cache/abcd02"));
        s1.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("write 404");

        let (mut s2, _) = rw_listener.accept().expect("accept rw PUT");
        let (m2, p2, headers, body) = read_http_request(&mut s2);
        assert_eq!((m2.as_str(), p2.as_str()), ("PUT", "/cache/abcd02"));
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer rw-tok")
        );
        let uploaded: CachedTestResult =
            serde_json::from_slice(&body).expect("valid uploaded JSON");
        assert_eq!(uploaded.exit_code, 0);
        assert!(uploaded.stdout_tail.contains("local-ok"));
        s2.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("write 201");
    });

    let rw_client = Arc::new(
        RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: format!("http://{rw_addr}/cache"),
            bearer_token: Some("rw-tok".to_owned()),
            read_only: false,
            timeout_ms: 2_000,
        })
        .expect("rw client"),
    );
    let mut store = MemoryStore::default();
    let rw_run = prepare_tests(
        &mut store,
        None,
        RunTarget::Staged {
            tx_id: 2,
            plan: Materialization::full(Snapshot::default(), &BTreeSet::new()),
        },
        TestRunSpec::new(pass_cmd, pass_args, Some(5_000), None),
    )
    .expect("prepare rw")
    .with_cache_key(Some("abcd02".to_owned()))
    .with_remote_cache(Some(rw_client));
    let rw_report = rw_run.run(&adapter).expect("run rw");
    rw_server.join().expect("rw server");
    assert!(rw_report.passed);
    assert!(!rw_report.cached);

    let fail_listener = TcpListener::bind("127.0.0.1:0").expect("bind fail");
    let fail_addr = fail_listener.local_addr().expect("fail addr");
    let fail_listener_srv = fail_listener.try_clone().expect("clone fail listener");
    let fail_server = thread::spawn(move || {
        let (mut stream, _) = fail_listener_srv.accept().expect("accept fail GET");
        let (method, path, _, _) = read_http_request(&mut stream);
        assert_eq!((method.as_str(), path.as_str()), ("GET", "/cache/abcd03"));
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("write 404");
    });

    let fail_client = Arc::new(
        RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: format!("http://{fail_addr}/cache"),
            bearer_token: Some("rw-tok".to_owned()),
            read_only: false,
            timeout_ms: 2_000,
        })
        .expect("fail client"),
    );
    let fail_run = prepare_tests(
        &mut store,
        None,
        RunTarget::Staged {
            tx_id: 3,
            plan: Materialization::full(Snapshot::default(), &BTreeSet::new()),
        },
        TestRunSpec::new(fail_cmd, fail_args, Some(5_000), None),
    )
    .expect("prepare fail")
    .with_cache_key(Some("abcd03".to_owned()))
    .with_remote_cache(Some(fail_client));
    let fail_report = fail_run.run(&adapter).expect("run fail");
    fail_server.join().expect("fail server");
    assert!(!fail_report.passed);
    fail_listener
        .set_nonblocking(true)
        .expect("nonblocking fail");
    assert!(
        matches!(fail_listener.accept(), Err(ref e) if e.kind() == ErrorKind::WouldBlock),
        "failing test run must never upload to L2"
    );
}

#[test]
fn sgp_server_remote_cache_builder_and_l2_hit_wakes_coalesced_follower() {
    use crate::SgpServer;
    use crate::test_runner::{
        CoalesceRole, CoalescedOutcome, InFlightTestCoalescer, Materialization, RunTarget,
        TestRunSpec, prepare_tests,
    };
    use sace_engine::MemoryStore;
    use sace_model::Snapshot;
    use std::collections::BTreeSet;
    use std::sync::mpsc;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().expect("local addr");
    let client = Arc::new(
        RemoteTestCacheClient::new(RemoteTestCacheConfig {
            base_url: format!("http://{addr}/cache"),
            bearer_token: None,
            read_only: true,
            timeout_ms: 2_000,
        })
        .expect("valid client"),
    );

    let server = SgpServer::new(3, 64).with_remote_cache(Some(Arc::clone(&client)));
    let attached = server.remote_cache().expect("remote cache attached");
    assert!(Arc::ptr_eq(attached, &client));
    let cleared = server.with_remote_cache(None);
    assert!(cleared.remote_cache().is_none());

    let expected = sample_entry(0, "coalesced-l2\n");
    let payload = serde_json::to_vec(&expected).expect("serialize");
    let (get_seen_tx, get_seen_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();

    let http_server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let (method, path, _, _) = read_http_request(&mut stream);
        assert_eq!((method.as_str(), path.as_str()), ("GET", "/cache/cafe99"));
        get_seen_tx.send(()).expect("signal get seen");
        release_rx.recv().expect("wait release");
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(hdr.as_bytes()).expect("write hdr");
        stream.write_all(&payload).expect("write body");
    });

    let coalescer = InFlightTestCoalescer::new();
    let mut store = MemoryStore::default();
    let leader_run = prepare_tests(
        &mut store,
        None,
        RunTarget::Staged {
            tx_id: 1,
            plan: Materialization::full(Snapshot::default(), &BTreeSet::new()),
        },
        TestRunSpec::new("/nonexistent-l2-leader-bin", Vec::new(), Some(5_000), None),
    )
    .expect("prepare leader")
    .with_cache_key(Some("cafe99".to_owned()))
    .with_coalescer(Some(coalescer.clone()))
    .with_remote_cache(Some(Arc::clone(&client)));

    let leader_thread = thread::spawn(move || {
        let adapter = sace_adapter_text::TextAdapter::from_spec("**").expect("adapter");
        leader_run.run(&adapter)
    });

    get_seen_rx.recv().expect("leader entered L2 GET");
    let follower = match coalescer.acquire("cafe99") {
        CoalesceRole::Follower(f) => f,
        CoalesceRole::Leader(_) => panic!("expected follower while leader L2 GET is in flight"),
    };
    let follower_thread = thread::spawn(move || follower.wait());
    release_tx.send(()).expect("release L2 response");

    let leader_report = leader_thread
        .join()
        .expect("leader join")
        .expect("leader L2 hit");
    let follower_outcome = follower_thread.join().expect("follower join");
    http_server.join().expect("http server join");

    assert!(leader_report.passed);
    assert!(leader_report.cached);
    assert_eq!(leader_report.projection_mode, "remote_cached");
    assert_eq!(leader_report.stdout, "coalesced-l2\n");
    assert_eq!(follower_outcome, CoalescedOutcome::Hit(expected));
    assert_eq!(coalescer.in_flight_count(), 0);
    assert_eq!(coalescer.stats().coalesced_hits, 1);
}

#[test]
fn remote_cache_trims_bearer_token_from_env_and_rejects_embedded_crlf() {
    let trimmed_cfg = RemoteTestCacheConfig::from_env_with(|k| match k {
        "SACE_CACHE_URL" => Some("http://127.0.0.1:9000/cache".to_owned()),
        "SACE_CACHE_TOKEN" => Some("  secret-token-from-file\r\n".to_owned()),
        _ => None,
    })
    .expect("config");
    assert_eq!(
        trimmed_cfg.bearer_token.as_deref(),
        Some("secret-token-from-file")
    );
    assert!(!trimmed_cfg.read_only);
    assert!(RemoteTestCacheClient::new(trimmed_cfg).is_ok());

    let blank_token_cfg = RemoteTestCacheConfig::from_env_with(|k| match k {
        "SACE_CACHE_URL" => Some("http://127.0.0.1:9000/cache".to_owned()),
        "SACE_CACHE_TOKEN" => Some("   \r\n\t ".to_owned()),
        _ => None,
    })
    .expect("config");
    assert_eq!(blank_token_cfg.bearer_token, None);
    assert!(blank_token_cfg.read_only);

    let injected_cfg = RemoteTestCacheConfig::from_env_with(|k| match k {
        "SACE_CACHE_URL" => Some("http://127.0.0.1:9000/cache".to_owned()),
        "SACE_CACHE_TOKEN" => Some("  tok\r\nX-Evil: 1\n".to_owned()),
        _ => None,
    })
    .expect("config");
    assert!(
        RemoteTestCacheClient::new(injected_cfg).is_err(),
        "embedded CRLF must still be rejected after trimming"
    );
}

#[test]
fn remote_cache_slowloris_headers_and_body_fail_open_within_total_timeout() {
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind slowloris");
    let addr = listener.local_addr().expect("slowloris addr");

    let server = thread::spawn(move || {
        // 1. GET with trickled response headers (20+ bytes * 80ms > 1600ms >> 200ms total cap)
        let (mut s1, _) = listener.accept().expect("accept 1");
        let _ = read_http_request(&mut s1);
        for &b in b"HTTP/1.1 200 OK\r\nX-Slow: 1\r\n\r\n" {
            if s1.write_all(&[b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }

        // 2. GET with fast headers and trickled body (20 bytes * 80ms = 1600ms >> 200ms total cap)
        let (mut s2, _) = listener.accept().expect("accept 2");
        let _ = read_http_request(&mut s2);
        let _ = s2.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n",
        );
        for &b in b"{\"exit_code\":0,\"x\":1}" {
            if s2.write_all(&[b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }

        // 3. PUT with trickled response headers
        let (mut s3, _) = listener.accept().expect("accept 3");
        let _ = read_http_request(&mut s3);
        for &b in b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n" {
            if s3.write_all(&[b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(80));
        }
    });

    let client = RemoteTestCacheClient::new(RemoteTestCacheConfig {
        base_url: format!("http://{addr}/cache"),
        bearer_token: Some("tok".to_owned()),
        read_only: false,
        timeout_ms: 200,
    })
    .expect("valid client");

    let t1 = super::super::wall_clock_now();
    assert_eq!(client.get("deadbeef01"), None);
    let d1 = t1.elapsed();
    assert!(
        d1 < Duration::from_secs(1),
        "slowloris headers must respect total 200ms timeout, took {d1:?}"
    );

    let t2 = super::super::wall_clock_now();
    assert_eq!(client.get("deadbeef02"), None);
    let d2 = t2.elapsed();
    assert!(
        d2 < Duration::from_secs(1),
        "slowloris body must respect total 200ms timeout, took {d2:?}"
    );

    let t3 = super::super::wall_clock_now();
    assert!(!client.put("deadbeef03", &sample_entry(0, "ok\n")));
    let d3 = t3.elapsed();
    assert!(
        d3 < Duration::from_secs(1),
        "slowloris PUT response must respect total 200ms timeout, took {d3:?}"
    );

    server.join().expect("slowloris server");
}
