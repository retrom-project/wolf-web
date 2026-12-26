//! Deterministic per-stage timing metrics and resource peak telemetry for headless CLI runs.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Summary statistics (in microseconds) over pure `WolfEngine::step_tick` execution durations.
///
/// Computed from exact sorted nearest-rank percentiles so `p50_us <= p95_us <= p99_us <= max_us`
/// holds unconditionally for every sample set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TickLatencyStats {
    pub count: u64,
    pub mean_us: f64,
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

impl TickLatencyStats {
    pub fn from_samples_us(samples: &[u64]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let count = sorted.len() as u64;
        let sum: u128 = sorted.iter().map(|&v| u128::from(v)).sum();
        let mean_us = (sum as f64) / (count as f64);
        let max_us = sorted[sorted.len() - 1];
        Self {
            count,
            mean_us,
            p50_us: percentile_sorted(&sorted, 50, 100),
            p95_us: percentile_sorted(&sorted, 95, 100),
            p99_us: percentile_sorted(&sorted, 99, 100),
            max_us,
        }
    }
}

fn percentile_sorted(sorted: &[u64], num: u128, den: u128) -> u64 {
    let n = sorted.len();
    if n == 0 {
        return 0;
    }
    let rank = (n as u128).saturating_mul(num).div_ceil(den);
    let idx = usize::try_from(rank.saturating_sub(1))
        .unwrap_or(n - 1)
        .min(n - 1);
    sorted[idx]
}

/// Peak resource counters sampled across a headless `boot-game` or `stress-game` run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcePeaks {
    /// Cumulative decoded VFS asset bytes read up to the end of the VM tick loop (sampled
    /// before final `--dump-frame` software rendering so frame dumps do not perturb this count).
    pub vfs_decoded_bytes: u64,
    /// Peak concurrent VM fibers observed across ticks.
    pub max_active_fibers: usize,
    /// Peak active picture entries observed across ticks.
    pub max_picture_entries: usize,
    /// Peak render scene quad count observed across ticks.
    pub max_quad_count: usize,
    /// Process peak resident set size (`VmHWM` from `/proc/self/status`) in bytes on Linux
    /// (`None` on non-Linux targets).
    ///
    /// Note: `VmHWM` is a process-lifetime high-water mark, so per-game accuracy holds in
    /// single-game subprocesses (`boot-game` / `stress-game`); multi-game corpus runs sharing a
    /// single process report cumulative process peak RSS up to that game.
    pub peak_rss_bytes: Option<u64>,
}

/// Per-stage wall-clock timing and resource peak breakdown for headless execution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PerfMetrics {
    pub vfs_mount_ms: f64,
    pub font_load_ms: f64,
    pub db_parse_ms: f64,
    pub vm_tick_us: TickLatencyStats,
    /// Total time spent in `SoftwareRenderer` rasterization and PNG encoding (`--dump-frame`,
    /// `--dump-ticks`, and `--enter-gameplay` render samples), strictly isolated from `vm_tick_us`.
    pub frame_dump_render_ms: f64,
    pub resource_peaks: ResourcePeaks,
}

/// Converts a [`Duration`] to milliseconds as `f64`.
#[inline]
pub fn duration_ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

/// Converts a [`Duration`] to whole microseconds saturating at `u64::MAX`.
#[inline]
pub fn duration_us_u64(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Parses the `VmHWM:` field from a Linux `/proc/self/status` document into bytes.
pub fn parse_proc_status_vm_hwm_bytes(status: &str) -> Option<u64> {
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("VmHWM:") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let value = parts.next()?.parse::<u64>().ok()?;
        let multiplier = match parts.next() {
            None | Some("kB" | "KB" | "KiB") => 1024u64,
            Some("B") => 1u64,
            Some("mB" | "MB" | "MiB") => 1024u64 * 1024u64,
            Some("gB" | "GB" | "GiB") => 1024u64 * 1024u64 * 1024u64,
            Some(_) => return None,
        };
        return value.checked_mul(multiplier);
    }
    None
}

/// Reads the current process's peak resident set size (`VmHWM`) in bytes using pure-safe
/// `/proc/self/status` inspection on Linux, returning `None` on non-Linux platforms.
///
/// Per-game RSS accuracy holds when each game runs in its own single-game subprocess.
pub fn read_peak_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        parse_proc_status_vm_hwm_bytes(&status)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(test)]
mod tests;
