use super::*;

#[test]
fn tick_latency_stats_empty_single_and_monotonic_percentiles() {
    let empty = TickLatencyStats::from_samples_us(&[]);
    assert_eq!(empty.count, 0);
    assert_eq!(empty.p50_us, 0);
    assert_eq!(empty.p95_us, 0);
    assert_eq!(empty.p99_us, 0);
    assert_eq!(empty.max_us, 0);

    let single = TickLatencyStats::from_samples_us(&[42]);
    assert_eq!(single.count, 1);
    assert!((single.mean_us - 42.0).abs() < 1e-9);
    assert_eq!(
        (single.p50_us, single.p95_us, single.p99_us, single.max_us),
        (42, 42, 42, 42)
    );

    let pair = TickLatencyStats::from_samples_us(&[90, 10]);
    assert_eq!(pair.count, 2);
    assert!((pair.mean_us - 50.0).abs() < 1e-9);
    assert_eq!(
        (pair.p50_us, pair.p95_us, pair.p99_us, pair.max_us),
        (10, 90, 90, 90)
    );
    assert!(pair.p50_us <= pair.p95_us && pair.p95_us <= pair.p99_us && pair.p99_us <= pair.max_us);

    let hundred: Vec<u64> = (1..=100).rev().collect();
    let stats = TickLatencyStats::from_samples_us(&hundred);
    assert_eq!(stats.count, 100);
    assert!((stats.mean_us - 50.5).abs() < 1e-9);
    assert_eq!(stats.p50_us, 50);
    assert_eq!(stats.p95_us, 95);
    assert_eq!(stats.p99_us, 99);
    assert_eq!(stats.max_us, 100);
    assert!(
        stats.p50_us <= stats.p95_us
            && stats.p95_us <= stats.p99_us
            && stats.p99_us <= stats.max_us
    );
}

#[test]
fn parses_proc_status_vm_hwm_in_bytes() {
    let sample = "\
Name:\twolf-cli
VmPeak:\t  123456 kB
VmSize:\t  100000 kB
VmHWM:\t   65432 kB
VmRSS:\t   40000 kB
";
    assert_eq!(parse_proc_status_vm_hwm_bytes(sample), Some(65_432 * 1024));
    assert_eq!(parse_proc_status_vm_hwm_bytes("Name:\twolf-cli\n"), None);
    assert_eq!(
        parse_proc_status_vm_hwm_bytes("VmHWM:\tnot_a_number kB\n"),
        None
    );
    assert_eq!(
        parse_proc_status_vm_hwm_bytes("VmHWM:\t4096 B\n"),
        Some(4096)
    );

    #[cfg(target_os = "linux")]
    assert!(
        read_peak_rss_bytes().is_some_and(|bytes| bytes > 0),
        "Linux /proc/self/status must report positive peak RSS"
    );
}
