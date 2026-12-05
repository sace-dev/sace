use super::{
    AgentRateLimiter, LatencyHistogram, MAX_PROCESS_GROUPS, PROMETHEUS_CONTENT_TYPE,
    ProcessGroupUsage, ProcessRow, ProcessTreeTotals, ServerMetrics, aggregate_process_rows,
    parse_cputime_micros, parse_proc_stat_cpu_micros, parse_proc_status_rss_bytes, parse_ps_line,
    parse_windows_process_rows, process_group_label, prometheus_response, rate_limit_response,
    windows_process_label,
};
use axum::http::{StatusCode, header};
use http_body_util::BodyExt;
use std::collections::BTreeMap;

#[test]
fn burst_is_spent_then_rejected_with_exact_retry_after() {
    // Burst 3, one token every 10 s.
    let limiter = AgentRateLimiter::new(3, 1, 10_000);
    for _ in 0..3 {
        assert_eq!(limiter.check_allow("a", 0), Ok(()));
    }
    assert_eq!(limiter.check_allow("a", 0), Err(10));
    assert_eq!(limiter.check_allow("a", 2_500), Err(8)); // 7.5 s left, rounded up
    assert_eq!(limiter.check_allow("a", 9_999), Err(1)); // 1 ms left still means 1 s
    assert_eq!(limiter.check_allow("a", 10_000), Ok(()));
    assert_eq!(limiter.check_allow("a", 10_000), Err(10));
}

#[test]
fn refill_is_exact_and_capped_at_burst() {
    // 4 tokens/s (one per 250 ms), burst 2.
    let limiter = AgentRateLimiter::per_second(4, 2);
    assert_eq!(limiter.check_allow("a", 1_000), Ok(()));
    assert_eq!(limiter.check_allow("a", 1_000), Ok(()));
    assert_eq!(limiter.check_allow("a", 1_000), Err(1));
    assert_eq!(limiter.check_allow("a", 1_249), Err(1));
    assert_eq!(limiter.check_allow("a", 1_250), Ok(()));
    assert_eq!(limiter.check_allow("a", 1_250), Err(1));
    // A long idle period refills to the burst and never beyond it.
    assert_eq!(limiter.check_allow("a", 60_000), Ok(()));
    assert_eq!(limiter.check_allow("a", 60_000), Ok(()));
    assert_eq!(limiter.check_allow("a", 60_000), Err(1));
}

#[test]
fn agents_are_isolated() {
    let limiter = AgentRateLimiter::new(1, 1, 1_000);
    assert_eq!(limiter.check_allow("a", 0), Ok(()));
    assert_eq!(limiter.check_allow("a", 0), Err(1));
    assert_eq!(limiter.check_allow("b", 0), Ok(()));
    assert_eq!(limiter.check_allow("b", 0), Err(1));
    assert_eq!(limiter.check_allow("a", 999), Err(1));
    assert_eq!(limiter.tracked_agents(), 2);
}

#[test]
fn clock_going_backwards_never_mints_tokens() {
    let limiter = AgentRateLimiter::new(1, 1, 1_000);
    assert_eq!(limiter.check_allow("a", 5_000), Ok(()));
    assert_eq!(limiter.check_allow("a", 4_000), Err(1));
    assert_eq!(limiter.check_allow("a", 5_999), Err(1));
    assert_eq!(limiter.check_allow("a", 6_000), Ok(()));
}

#[test]
fn idle_buckets_are_evicted_so_ephemeral_agents_do_not_leak() {
    // 10 tokens/s, burst 5: an empty-ish bucket is full again after 500 ms.
    let limiter = AgentRateLimiter::per_second(10, 5);
    for i in 0..10_000 {
        assert_eq!(limiter.check_allow(&format!("ephemeral-{i}"), 0), Ok(()));
    }
    for _ in 0..5 {
        assert_eq!(limiter.check_allow("hot", 400), Ok(()));
    }
    assert_eq!(limiter.check_allow("hot", 400), Err(1));
    assert_eq!(limiter.tracked_agents(), 10_001);

    // The sweep at 500 ms drops every bucket that has refilled to capacity, keeps "hot".
    assert_eq!(limiter.check_allow("survivor", 500), Ok(()));
    assert_eq!(limiter.tracked_agents(), 2);

    // "hot" kept its partially drained state: 100 ms * 10/s = exactly one token.
    assert_eq!(limiter.check_allow("hot", 500), Ok(()));
    assert_eq!(limiter.check_allow("hot", 500), Err(1));

    // Eviction is lossless: a returning ephemeral agent has its full burst.
    for _ in 0..5 {
        assert_eq!(limiter.check_allow("ephemeral-0", 500), Ok(()));
    }
    assert_eq!(limiter.check_allow("ephemeral-0", 500), Err(1));
}

#[test]
fn zero_configuration_is_clamped_instead_of_wedging_shut() {
    let limiter = AgentRateLimiter::new(0, 0, 0);
    assert_eq!(limiter.check_allow("a", 0), Ok(()));
    assert_eq!(limiter.check_allow("a", 0), Err(1));
    assert_eq!(limiter.check_allow("a", 1), Ok(()));
}

#[test]
fn histogram_buckets_are_cumulative_and_le_inclusive() {
    let histogram = LatencyHistogram::new();
    for ms in [0, 1, 2, 5, 50, 999, 1_000, 1_001, 60_000] {
        histogram.observe_ms(ms);
    }
    assert_eq!(histogram.count(), 9);
    assert_eq!(histogram.sum_ms(), 63_058);
    let mut out = String::new();
    histogram.render_prometheus(&mut out, "x_ms", "Test latency.");
    let expected = "# HELP x_ms Test latency.\n\
                    # TYPE x_ms histogram\n\
                    x_ms_bucket{le=\"1\"} 2\n\
                    x_ms_bucket{le=\"5\"} 4\n\
                    x_ms_bucket{le=\"20\"} 4\n\
                    x_ms_bucket{le=\"50\"} 5\n\
                    x_ms_bucket{le=\"200\"} 5\n\
                    x_ms_bucket{le=\"1000\"} 7\n\
                    x_ms_bucket{le=\"+Inf\"} 9\n\
                    x_ms_sum 63058\n\
                    x_ms_count 9\n";
    assert_eq!(out, expected);
}

#[test]
fn histogram_is_lock_free_and_loses_no_samples_under_contention() {
    let histogram = LatencyHistogram::new();
    std::thread::scope(|scope| {
        for t in 0..8_u64 {
            let histogram = &histogram;
            scope.spawn(move || {
                for i in 0..1_000_u64 {
                    histogram.observe_ms((t * 1_000 + i) % 1_500);
                }
            });
        }
    });
    assert_eq!(histogram.count(), 8_000);
    let mut out = String::new();
    histogram.render_prometheus(&mut out, "y_ms", "Contended.");
    assert!(out.contains("y_ms_bucket{le=\"+Inf\"} 8000\n"));
    assert!(out.contains("y_ms_count 8000\n"));
}

#[test]
fn gauges_move_both_ways_and_saturate_at_zero() {
    let metrics = ServerMetrics::new();
    ServerMetrics::inc(&metrics.active_txs_gauge);
    ServerMetrics::inc(&metrics.active_txs_gauge);
    ServerMetrics::dec(&metrics.active_txs_gauge);
    ServerMetrics::dec(&metrics.sse_subscribers_gauge);
    ServerMetrics::set(&metrics.compiler_queue_depth_gauge, 7);
    let text = metrics.render_prometheus();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.contains(&"sace_active_txs 1"));
    assert!(lines.contains(&"sace_sse_subscribers 0"));
    assert!(lines.contains(&"sace_compiler_queue_depth 7"));
}

#[test]
fn prometheus_exposition_is_well_formed() {
    let metrics = ServerMetrics::new();
    for _ in 0..3 {
        ServerMetrics::inc(&metrics.requests_total);
    }
    ServerMetrics::inc(&metrics.rate_limited_total);
    metrics.read_duration_ms.observe_ms(3);
    metrics.commit_duration_ms.observe_ms(250);
    let text = metrics.render_prometheus();
    assert!(text.ends_with('\n'));
    let lines: Vec<&str> = text.lines().collect();
    for expected in [
        "# TYPE sace_requests_total counter",
        "sace_requests_total 3",
        "sace_rate_limited_total 1",
        "sace_commits_failed_total 0",
        "# TYPE sace_active_txs gauge",
        "# TYPE sace_read_duration_ms histogram",
        "sace_read_duration_ms_bucket{le=\"1\"} 0",
        "sace_read_duration_ms_bucket{le=\"5\"} 1",
        "sace_read_duration_ms_bucket{le=\"+Inf\"} 1",
        "sace_read_duration_ms_sum 3",
        "sace_read_duration_ms_count 1",
        "# TYPE sace_commit_duration_ms histogram",
        "sace_commit_duration_ms_bucket{le=\"200\"} 0",
        "sace_commit_duration_ms_bucket{le=\"1000\"} 1",
        "sace_commit_duration_ms_sum 250",
        "sace_commit_duration_ms_count 1",
    ] {
        assert!(
            lines.contains(&expected),
            "missing line {expected:?} in:\n{text}"
        );
    }

    // Structure: each family has exactly one `# TYPE`, declared before its samples, and
    // every sample is `<family>[_bucket|_sum|_count][{labels}] <u64>`.
    let mut families: BTreeMap<&str, &str> = BTreeMap::new();
    for line in &lines {
        if let Some(decl) = line.strip_prefix("# TYPE ") {
            let (name, kind) = decl.split_once(' ').expect("TYPE has a kind");
            assert!(matches!(kind, "counter" | "gauge" | "histogram"));
            assert!(
                families.insert(name, kind).is_none(),
                "duplicate TYPE {name}"
            );
            continue;
        }
        if line.starts_with("# HELP ") {
            continue;
        }
        let (series, value) = line.rsplit_once(' ').expect("sample has a value");
        value.parse::<f64>().expect("sample value is a number");
        let name = series.split('{').next().expect("series has a name");
        let family = ["_bucket", "_sum", "_count"]
            .iter()
            .find_map(|suffix| {
                name.strip_suffix(suffix)
                    .filter(|base| families.get(base) == Some(&"histogram"))
            })
            .unwrap_or(name);
        assert!(
            families.contains_key(family),
            "sample {line:?} precedes its TYPE"
        );
    }
    assert_eq!(families.len(), 16);
}

fn aggregate_ps_output(stdout: &str, root: u32, skip_pid: u32) -> Option<super::ProcessSample> {
    aggregate_process_rows(
        stdout.lines().filter_map(parse_ps_line),
        root,
        skip_pid,
        |command| process_group_label(&command.split_whitespace().collect::<Vec<_>>()),
    )
}

#[test]
fn ps_output_parses_macos_and_linux_cputime_forms() {
    assert_eq!(
        parse_ps_line("4242 1 13856 0:00.08 node").map(|row| (row.rss_bytes, row.cpu_micros)),
        Some((13_856 * 1024, 80_000))
    );
    // macOS lets minutes run past 59; Linux procps prints `[DD-]HH:MM:SS`.
    assert_eq!(parse_cputime_micros("125:07.50"), Some(7_507_500_000));
    assert_eq!(parse_cputime_micros("01:02:03"), Some(3_723_000_000));
    assert_eq!(parse_cputime_micros("1-02:03:04"), Some(93_784_000_000));
    assert_eq!(parse_cputime_micros("0:01.1234567"), Some(1_123_456));
    for bad in ["", "1::2", "0:0x", "0:01.5e", "-1:00"] {
        assert_eq!(parse_cputime_micros(bad), None, "{bad:?}");
    }
    assert_eq!(parse_ps_line("7 1  0:00.01"), None);
    assert_eq!(parse_ps_line("7 1 abc 0:00.01"), None);
    assert_eq!(parse_ps_line("7 1 1024 invalid"), None);
    assert_eq!(
        parse_ps_line("  4242     1  13856   0:00.08 /usr/bin/node /r/adapters/ts/a b.js"),
        Some(ProcessRow {
            pid: 4242,
            parent: 1,
            rss_bytes: 13_856 * 1024,
            cpu_micros: 80_000,
            command: "/usr/bin/node /r/adapters/ts/a b.js",
        })
    );
    // The command column is optional (e.g. a zombie with no argv).
    assert_eq!(
        parse_ps_line("7 1 0 0:00.00").map(|row| row.command),
        Some("")
    );
    assert_eq!(parse_ps_line("7 1 0"), None);
    assert_eq!(parse_ps_line("x 1 0 0:00.00 cmd"), None);
}

#[test]
fn process_group_labels_name_adapters_interpreters_and_binaries() {
    let label = |cmd: &str| process_group_label(&cmd.split_whitespace().collect::<Vec<_>>());
    assert_eq!(
        label("/repo/target/release/sace-adapter-rs --stdio"),
        "sace-adapter-rs"
    );
    assert_eq!(
        label("/usr/bin/node /repo/adapters/ts/dist/main.js --stdio"),
        "node (adapters/ts)"
    );
    assert_eq!(
        label("node --enable-source-maps adapters/sfc/dist/index.js"),
        "node (adapters/sfc)"
    );
    assert_eq!(
        label("/opt/homebrew/bin/node /x/adapters/quint/bin/run.mjs"),
        "node (adapters/quint)"
    );
    assert_eq!(
        label("/usr/bin/python3 -u /repo/adapters/py/sace_adapter.py"),
        "python3 (adapters/py)"
    );
    assert_eq!(
        label(r"C:\tools\node.exe C:\repo\adapters\ts\main.js"),
        "node (adapters/ts)"
    );
    assert_eq!(
        label("python3.12 tools/worker.py"),
        "python3.12 (worker.py)"
    );
    assert_eq!(label("node"), "node");
    assert_eq!(label("/usr/local/bin/gopls serve"), "gopls");
    // `nodemon` is not the `node` interpreter, so it keeps its own basename.
    assert_eq!(label("/usr/bin/nodemon adapters/ts/x.js"), "nodemon");
    assert_eq!(process_group_label(&[]), "unknown");
    assert_eq!(process_group_label(&["/"]), "unknown");
}

#[test]
fn ps_rows_split_server_rss_from_grouped_adapter_descendants() {
    let ps = "  100     1  51200   0:01.00 /usr/local/bin/sace-server serve
  200   100  10240   0:00.50 /repo/target/release/sace-adapter-rs
  201   100  20480   0:00.25 node /repo/adapters/ts/dist/main.js
  202   100  30720   0:00.25 node /repo/adapters/ts/dist/main.js
  300   202   4096   0:00.10 /usr/bin/python3 /repo/adapters/py/main.py
  400     1  99999   0:09.00 /usr/bin/unrelated
  500   100   1024   0:00.00 ps -A
";
    let sample = aggregate_ps_output(ps, 100, 500).expect("root row present");
    assert_eq!(sample.server_rss_bytes, 51_200 * 1024);
    assert_eq!(
        sample.adapters_rss_bytes,
        (10_240 + 20_480 + 30_720 + 4_096) * 1024
    );
    assert_eq!(
        sample.rss_bytes,
        sample.server_rss_bytes + sample.adapters_rss_bytes,
        "the legacy total stays server + descendants"
    );
    assert_eq!(sample.adapter_process_count, 4);
    assert_eq!(sample.cpu_micros, 2_100_000);
    assert_eq!(
        sample.adapter_groups,
        vec![
            ProcessGroupUsage {
                name: "node (adapters/ts)".to_owned(),
                count: 2,
                rss_bytes: 51_200 * 1024,
            },
            ProcessGroupUsage {
                name: "sace-adapter-rs".to_owned(),
                count: 1,
                rss_bytes: 10_240 * 1024,
            },
            ProcessGroupUsage {
                name: "python3 (adapters/py)".to_owned(),
                count: 1,
                rss_bytes: 4_096 * 1024,
            },
        ]
    );
    assert_eq!(aggregate_ps_output(ps, 999, 500), None, "root row missing");

    // A server without descendants reports its own RSS as the whole total.
    let alone = aggregate_ps_output("  100 1 2048 0:00.01 sace-server\n", 100, 1)
        .expect("root row present");
    assert_eq!(alone.rss_bytes, 2_048 * 1024);
    assert_eq!(alone.server_rss_bytes, 2_048 * 1024);
    assert_eq!(alone.adapters_rss_bytes, 0);
    assert_eq!(alone.adapter_process_count, 0);
    assert!(alone.adapter_groups.is_empty());
}

#[test]
fn windows_process_listing_accepts_one_object_or_an_array() {
    let row =
        r#"{"ProcessId":100,"ParentProcessId":1,"WorkingSetSize":"8193","CommandLine":"sace.exe"}"#;
    let sample = |output: &str| {
        aggregate_process_rows(
            parse_windows_process_rows(output),
            100,
            500,
            windows_process_label,
        )
    };
    let single = sample(row).expect("the server row is present");
    assert_eq!(single.server_rss_bytes, 8193);
    assert_eq!(single.rss_bytes, 8193);
    assert_eq!(single.adapters_rss_bytes, 0);
    assert_eq!(sample(&format!("[{row}]")), Some(single.clone()));
    assert_eq!(sample(&format!("\u{feff}{row}")), Some(single));
}

#[test]
fn windows_process_listing_converts_cpu_ticks_without_overflow() {
    let rows = parse_windows_process_rows(
        r#"[
          {"ProcessId":1,"ParentProcessId":0,"KernelModeTime":11,"UserModeTime":"29"},
          {"ProcessId":2,"ParentProcessId":1,"KernelModeTime":null,"UserModeTime":"102"},
          {"ProcessId":3,"ParentProcessId":1,"KernelModeTime":"18446744073709551615",
           "UserModeTime":18446744073709551615},
          {"ProcessId":4,"ParentProcessId":1,"UserModeTime":"invalid"}
        ]"#,
    );
    let micros: Vec<u64> = rows.iter().map(|row| row.cpu_micros).collect();
    assert_eq!(micros, [4, 10, 3_689_348_814_741_910_323, 0]);
}

#[cfg(windows)]
#[test]
fn live_windows_sample_reports_rss_and_accumulates_cpu_time() {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use tokio::time::Instant;

    let metrics = ServerMetrics::new();
    assert!(metrics.refresh_process_sample(10_000));
    assert!(metrics.server_rss_bytes_gauge.load(Ordering::Relaxed) > 0);
    let before = metrics.process_cpu_micros_total.load(Ordering::Relaxed);
    let started = Instant::now();
    let mut n = 1_u64;
    while started.elapsed() < Duration::from_millis(250) {
        for _ in 0..1_000 {
            n = std::hint::black_box(n.wrapping_mul(3));
        }
    }
    assert!(metrics.refresh_process_sample(11_000));
    assert!(metrics.process_cpu_micros_total.load(Ordering::Relaxed) > before);
}

#[test]
fn process_refresh_does_not_start_a_second_sample_while_one_is_running() {
    let metrics = ServerMetrics::new();
    let mut running = metrics.process_sampled_at_ms.lock().unwrap();
    *running = Some(10_000);
    assert!(!metrics.refresh_process_sample(20_000));
}

#[test]
fn windows_process_listing_counts_only_descendants_and_groups_quoted_paths() {
    let json = r#"[
      {"ProcessId":301,"ParentProcessId":300,"WorkingSetSize":2048,"CommandLine":{}},
      {"ProcessId":100,"ParentProcessId":1,"WorkingSetSize":8192,"CommandLine":"sace.exe"},
      {"ProcessId":200,"ParentProcessId":100,"WorkingSetSize":4096,
       "CommandLine":"\"C:\\Program Files\\nodejs\\node.exe\" \"C:\\My Repo\\adapters\\ts\\dist\\index.js\""},
      {"ProcessId":201,"ParentProcessId":100,"WorkingSetSize":4096,
       "CommandLine":"node.exe C:\\repo\\adapters\\ts\\dist\\index.js"},
      {"ProcessId":300,"ParentProcessId":201,"WorkingSetSize":null,"CommandLine":null},
      {"ProcessId":400,"ParentProcessId":1,"WorkingSetSize":65536,"CommandLine":"unrelated.exe"},
      {"ProcessId":500,"ParentProcessId":100,"WorkingSetSize":65536,"CommandLine":"powershell.exe"},
      {"ProcessId":501,"ParentProcessId":500,"WorkingSetSize":65536,"CommandLine":"child.exe"},
      {"ProcessId":"invalid","ParentProcessId":100,"WorkingSetSize":65536,"CommandLine":"invalid.exe"}
    ]"#;
    let sample = aggregate_process_rows(
        parse_windows_process_rows(json),
        100,
        500,
        windows_process_label,
    )
    .expect("the server row is present");
    assert_eq!(sample.server_rss_bytes, 8192);
    assert_eq!(sample.rss_bytes, 18_432);
    assert_eq!(sample.adapters_rss_bytes, 10_240);
    assert_eq!(sample.adapter_process_count, 4);
    assert_eq!(
        sample.adapter_groups,
        [
            ProcessGroupUsage {
                name: "node (adapters/ts)".to_owned(),
                count: 2,
                rss_bytes: 8192,
            },
            ProcessGroupUsage {
                name: "unknown".to_owned(),
                count: 2,
                rss_bytes: 2048,
            },
        ]
    );
}

#[test]
fn windows_process_listing_fails_cleanly_for_empty_or_invalid_output() {
    for output in [
        "",
        "[]",
        "null",
        "not JSON",
        r#"{"ProcessId":200,"ParentProcessId":1}"#,
    ] {
        assert_eq!(
            aggregate_process_rows(
                parse_windows_process_rows(output),
                100,
                500,
                windows_process_label,
            ),
            None,
            "{output:?}"
        );
    }
}

#[test]
fn process_groups_are_bounded_with_an_other_bucket() {
    let mut tree = ProcessTreeTotals::new(1_000, 0);
    for i in 0..(MAX_PROCESS_GROUPS as u64 + 10) {
        tree.add_descendant(format!("bin-{i:02}"), 100 + i, 0);
    }
    let sample = tree.finish();
    assert_eq!(sample.adapter_groups.len(), MAX_PROCESS_GROUPS);
    assert_eq!(sample.adapter_process_count, MAX_PROCESS_GROUPS as u64 + 10);
    let other = sample
        .adapter_groups
        .iter()
        .find(|group| group.name == "other")
        .expect("tail folded into other");
    assert_eq!(other.count, 11);
    let total: u64 = sample.adapter_groups.iter().map(|g| g.rss_bytes).sum();
    assert_eq!(total, sample.adapters_rss_bytes);
    assert!(
        sample
            .adapter_groups
            .windows(2)
            .all(|pair| pair[0].rss_bytes >= pair[1].rss_bytes),
        "groups stay sorted by RSS desc"
    );
}

#[test]
fn procfs_rss_and_cpu_parse_without_page_size_or_unsafe() {
    let status = "Name:\tsace-server\nVmPeak:\t  99999 kB\nVmRSS:\t   20480 kB\nThreads:\t9\n";
    assert_eq!(parse_proc_status_rss_bytes(status), Some(20_480 * 1024));
    assert_eq!(parse_proc_status_rss_bytes("Name:\tx\n"), None);
    // Include the CPU time of children that have already exited and been waited for.
    let stat = "4242 (sace (srv) x) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 50 75 25 20 0 9 0";
    assert_eq!(parse_proc_stat_cpu_micros(stat), Some(4_000_000));
    assert_eq!(parse_proc_stat_cpu_micros("4242 (x) S 1 2"), None);
}

// Exercise the Unix sampler with a live `sleep` child.
#[cfg(unix)]
#[test]
fn live_process_rss_and_cpu_are_exported_and_refreshes_are_time_gated() {
    let metrics = ServerMetrics::new();
    // A live child must show up as a descendant, separate from the server's own RSS.
    let mut child = sace_host::command("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    assert!(
        metrics.refresh_process_sample(10_000),
        "first sample is taken"
    );
    let _ = child.kill();
    let _ = child.wait();
    let load =
        |gauge: &std::sync::atomic::AtomicU64| gauge.load(std::sync::atomic::Ordering::Relaxed);
    let server = load(&metrics.server_rss_bytes_gauge);
    let adapters = load(&metrics.adapters_rss_bytes_gauge);
    assert!(server > 1_000_000, "server's own RSS is positive: {server}");
    assert_eq!(
        load(&metrics.process_rss_bytes_gauge),
        server + adapters,
        "the total RSS is exactly server + descendants"
    );
    assert!(load(&metrics.adapter_process_count_gauge) >= 1);
    let groups = metrics.adapter_groups();
    assert!(
        groups.iter().any(|group| group.name == "sleep"),
        "the sleep child is labelled by basename: {groups:?}"
    );
    assert!(!metrics.refresh_process_sample(10_500), "gated within 1 s");
    assert!(
        metrics.refresh_process_sample(11_000),
        "due again after 1 s"
    );
    let text = metrics.render_prometheus();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.contains(&"# TYPE sace_process_rss_bytes gauge"));
    assert!(lines.contains(&"# TYPE sace_process_cpu_seconds_total counter"));
    let sample = |name: &str| -> f64 {
        let prefix = format!("{name} ");
        lines
            .iter()
            .find_map(|line| line.strip_prefix(prefix.as_str()))
            .and_then(|v| v.parse().ok())
            .expect("metric sample present")
    };
    let rss = sample("sace_process_rss_bytes");
    assert!(
        rss > 1_000_000.0,
        "live test process RSS is positive: {rss}"
    );
    assert!(sample("sace_process_cpu_seconds_total") >= 0.0);
}

#[tokio::test]
async fn metrics_response_uses_prometheus_content_type() {
    let metrics = ServerMetrics::new();
    ServerMetrics::inc(&metrics.commits_total);
    let response = prometheus_response(&metrics);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some(PROMETHEUS_CONTENT_TYPE)
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.lines().any(|line| line == "sace_commits_total 1"));
}

#[tokio::test]
async fn rate_limit_response_is_429_with_retry_after_and_json_body() {
    let response = rate_limit_response(7);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("7")
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], false);
    assert_eq!(json["error"]["code"], "rate_limited");
    assert_eq!(json["error"]["retry_after_secs"], 7);

    let clamped = rate_limit_response(0);
    assert_eq!(
        clamped
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
}

#[test]
fn limiter_verdict_feeds_the_429_response() {
    let limiter = AgentRateLimiter::new(1, 1, 30_000);
    assert_eq!(limiter.check_allow("a", 0), Ok(()));
    let retry_after = limiter.check_allow("a", 0).unwrap_err();
    assert_eq!(retry_after, 30);
    let response = rate_limit_response(retry_after);
    assert_eq!(
        response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
        Some("30")
    );
}
