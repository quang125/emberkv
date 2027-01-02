//! Text result file formatting and `STATS` capture (`docs/stages/stage-9.md`
//! T-9.1 criterion 5).

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

use emberkv_client::Client;
use emberkv_uring::sys::CpuTime;

/// `STATS` text collected from every shard, ordered by shard id.
pub type StatsSnapshot = Vec<(u16, String)>;
pub(crate) const SAMPLE_SECONDS: u64 = 5;

fn render_rate_bounds(out: &mut String, rates: &[f64]) {
    let min = rates.iter().copied().fold(f64::INFINITY, f64::min);
    let max = rates.iter().copied().fold(0.0, f64::max);
    let _ = writeln!(out, "min_ops_per_s={min:.1}\nmax_ops_per_s={max:.1}");
}

/// Reads `STATS` from every shard accessible through `client` (`0..nshards`).
/// `Client::stats` returns `InvalidInput` once `shard >= nshards`.
pub fn collect_tcp_stats(client: &mut Client) -> Result<StatsSnapshot, String> {
    let mut out = Vec::new();
    for shard in 0u16..=u16::MAX {
        match client.stats(shard) {
            Ok(text) => out.push((shard, text)),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput && !out.is_empty() => break,
            Err(e) => return Err(format!("STATS shard {shard}: {e}")),
        }
        if shard == u16::MAX {
            break;
        }
    }
    Ok(out)
}

/// Complete record of one benchmark run written when `--out <path>` is given.
#[derive(Debug, Clone)]
pub struct RunReport {
    pub params: Vec<(String, String)>,
    /// Workload TCP sockets actually opened (`conns * nshards` for Ember TCP,
    /// `conns` for RESP TCP, `0` for embedded).
    pub client_connections: usize,
    pub ops: u64,
    pub requests: u64,
    pub elapsed_s: f64,
    pub ops_per_s: f64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub p999_us: f64,
    pub hit_cache: u64,
    pub miss_cache: u64,
    pub hit_durable: u64,
    pub miss_durable: u64,
    /// Requests answered `ERR_FULL` or `ERR_CORRUPT`: not operations, so not
    /// in `ops`, the throughput or the latencies.
    pub err_full: u64,
    pub err_corrupt: u64,
    /// Operations slower than 100 s, the largest latency that is measured.
    pub latency_over_100s: u64,
    /// Process-wide CPU time (user + system) consumed during the measured
    /// window in embedded mode.
    pub cpu_time: Option<CpuTime>,
    /// Open-loop pacing mode (`"spin"` or `"sleep"`), present only in open loop.
    pub pacing: Option<&'static str>,
    /// Open-loop sends that started later than 20 us after their schedule.
    pub late_starts: Option<u64>,
    pub shard_ops: Vec<u64>,
    pub warmup_windows: Vec<f64>,
    pub measure_windows: Vec<f64>,
    pub warmup_elapsed_s: f64,
    pub warmup_stable_spread_pct: Option<f64>,
    pub warmup_ssd_bytes_written: Option<u64>,
    pub measure_ssd_bytes_written: Option<u64>,
    pub warmup_device_bytes_written: Option<u64>,
    pub measure_device_bytes_written: Option<u64>,
    pub shutdown_device_bytes_written: Option<u64>,
    pub stats_before: StatsSnapshot,
    pub stats_after: StatsSnapshot,
    pub resp_durable: bool,
    pub emberkv_stats_absent: bool,
    pub info_before: Option<String>,
    pub info_after: Option<String>,
}

/// A latency in microseconds; `INCONCLUSIVE` when it is not finite, which
/// means the percentile lies above the measured range.
pub fn format_us(us: f64) -> String {
    if us.is_finite() {
        format!("{us:.1}")
    } else {
        "INCONCLUSIVE".to_string()
    }
}

/// Formats `hits / (hits + misses)` to four decimals, or `"na"` when there were no GETs.
pub fn format_hit_rate(hits: u64, misses: u64) -> String {
    let total = hits + misses;
    if total == 0 {
        "na".to_string()
    } else {
        format!("{:.4}", hits as f64 / total as f64)
    }
}

/// Formats integer microseconds as decimal seconds with 6 fractional digits so
/// `cpu_user_s + cpu_sys_s == cpu_s` holds with no rounding drift.
pub fn format_micros_as_s(us: u64) -> String {
    format!("{}.{:06}", us / 1_000_000, us % 1_000_000)
}

/// Formats operations per CPU second rounded to an integer, or `"na"` when CPU
/// time is zero.
pub fn format_ops_per_cpu_s(ops: u64, cpu: CpuTime) -> String {
    let total_us = cpu.total_us();
    if total_us == 0 {
        "na".to_string()
    } else {
        format!("{:.0}", ops as f64 / (total_us as f64 / 1_000_000.0))
    }
}

impl RunReport {
    pub fn render(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(s, "[params]");
        for (k, v) in &self.params {
            let _ = writeln!(s, "{k}={v}");
        }
        let _ = writeln!(s, "client_connections={}", self.client_connections);
        let _ = writeln!(s, "[result]");
        let _ = writeln!(s, "ops={}", self.ops);
        let _ = writeln!(s, "requests={}", self.requests);
        let _ = writeln!(s, "elapsed_s={:.6}", self.elapsed_s);
        let _ = writeln!(s, "ops_per_s={:.0}", self.ops_per_s);
        let _ = writeln!(s, "p50_us={}", format_us(self.p50_us));
        let _ = writeln!(s, "p99_us={}", format_us(self.p99_us));
        let _ = writeln!(s, "p999_us={}", format_us(self.p999_us));
        let _ = writeln!(s, "err_full={}", self.err_full);
        let _ = writeln!(s, "err_corrupt={}", self.err_corrupt);
        let _ = writeln!(s, "latency_over_100s={}", self.latency_over_100s);
        if let Some(p) = self.pacing {
            let _ = writeln!(s, "pacing={p}");
        }
        if let Some(late) = self.late_starts {
            let _ = writeln!(s, "late_starts={late}");
        }
        let _ = writeln!(
            s,
            "hit_ratio={}",
            format_hit_rate(
                self.hit_cache + self.hit_durable,
                self.miss_cache + self.miss_durable
            )
        );
        let _ = writeln!(s, "hit_cache={}", self.hit_cache);
        let _ = writeln!(s, "miss_cache={}", self.miss_cache);
        let _ = writeln!(
            s,
            "hit_rate_cache={}",
            format_hit_rate(self.hit_cache, self.miss_cache)
        );
        let _ = writeln!(s, "hit_durable={}", self.hit_durable);
        let _ = writeln!(s, "miss_durable={}", self.miss_durable);
        let _ = writeln!(
            s,
            "hit_rate_durable={}",
            format_hit_rate(self.hit_durable, self.miss_durable)
        );
        if self.resp_durable {
            let _ = writeln!(s, "resp_class=durable durability=server_config");
        }
        if self.emberkv_stats_absent {
            let _ = writeln!(s, "emberkv_stats=absent");
        }
        if let Some(cpu) = self.cpu_time {
            let _ = writeln!(s, "cpu_user_s={}", format_micros_as_s(cpu.user_us));
            let _ = writeln!(s, "cpu_sys_s={}", format_micros_as_s(cpu.sys_us));
            let _ = writeln!(s, "cpu_s={}", format_micros_as_s(cpu.total_us()));
            let _ = writeln!(s, "ops_per_cpu_s={}", format_ops_per_cpu_s(self.ops, cpu));
        }
        if let Some(b) = self.measure_ssd_bytes_written {
            let _ = writeln!(s, "measure_ssd_bytes_written={b}");
        }
        if let Some(b) = self.measure_device_bytes_written {
            let _ = writeln!(s, "measure_device_bytes_written={b}");
        }
        if let Some(b) = self.shutdown_device_bytes_written {
            let _ = writeln!(s, "shutdown_device_bytes_written={b}");
        }
        if !self.shard_ops.is_empty() {
            let _ = writeln!(s, "[per_shard]");
            for (shard, &count) in self.shard_ops.iter().enumerate() {
                let rate = if self.elapsed_s > 0.0 {
                    count as f64 / self.elapsed_s
                } else {
                    0.0
                };
                let _ = writeln!(s, "shard_{shard}_ops={count}");
                let _ = writeln!(s, "shard_{shard}_ops_per_s={rate:.0}");
            }
        }
        if !self.warmup_windows.is_empty() {
            let _ = writeln!(s, "[warmup]");
            let _ = writeln!(s, "windows={}", self.warmup_windows.len());
            let _ = writeln!(s, "elapsed_s={:.6}", self.warmup_elapsed_s);
            if let Some(sp) = self.warmup_stable_spread_pct {
                let _ = writeln!(s, "stable_spread_pct={sp:.2}");
            }
            if !self.measure_windows.is_empty() {
                render_rate_bounds(&mut s, &self.warmup_windows);
            }
            for (i, w) in self.warmup_windows.iter().enumerate() {
                let _ = writeln!(s, "window_{}_ops_per_s={w:.1}", i + 1);
            }
            if let Some(b) = self.warmup_ssd_bytes_written {
                let _ = writeln!(s, "warmup_ssd_bytes_written={b}");
            }
            if let Some(b) = self.warmup_device_bytes_written {
                let _ = writeln!(s, "warmup_device_bytes_written={b}");
            }
        }
        if !self.measure_windows.is_empty() {
            let _ = writeln!(s, "[measurement_windows]");
            let _ = writeln!(s, "windows={}", self.measure_windows.len());
            render_rate_bounds(&mut s, &self.measure_windows);
            for (i, rate) in self.measure_windows.iter().enumerate() {
                let _ = writeln!(s, "window_{}_ops_per_s={rate:.1}", i + 1);
            }
        }
        for (shard, text) in &self.stats_before {
            let _ = writeln!(s, "[stats_before:shard={shard}]");
            s.push_str(text);
            if !text.ends_with('\n') {
                s.push('\n');
            }
        }
        for (shard, text) in &self.stats_after {
            let _ = writeln!(s, "[stats_after:shard={shard}]");
            s.push_str(text);
            if !text.ends_with('\n') {
                s.push('\n');
            }
        }
        if let Some(text) = &self.info_before {
            let _ = writeln!(s, "[info_before]");
            s.push_str(text);
            if !text.ends_with('\n') {
                s.push('\n');
            }
        }
        if let Some(text) = &self.info_after {
            let _ = writeln!(s, "[info_after]");
            s.push_str(text);
            if !text.ends_with('\n') {
                s.push('\n');
            }
        }
        s
    }

    pub fn write_to(&self, path: &Path) -> Result<(), String> {
        fs::write(path, self.render())
            .map_err(|e| format!("cannot write result file {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_renders_params_metrics_and_full_stats_before_and_after() {
        let report = RunReport {
            params: vec![
                ("command".into(), "ycsb".into()),
                ("workload".into(), "A".into()),
                ("keys".into(), "1000".into()),
            ],
            client_connections: 4,
            ops: 500,
            requests: 500,
            elapsed_s: 0.5,
            ops_per_s: 1000.0,
            p50_us: 12.3,
            p99_us: 45.6,
            p999_us: 78.9,
            hit_cache: 150,
            miss_cache: 50,
            hit_durable: 0,
            miss_durable: 0,
            err_full: 7,
            err_corrupt: 0,
            latency_over_100s: 0,
            cpu_time: None,
            pacing: None,
            late_starts: None,
            shard_ops: vec![300, 200],
            warmup_windows: Vec::new(),
            measure_windows: Vec::new(),
            warmup_elapsed_s: 0.0,
            warmup_stable_spread_pct: None,
            warmup_ssd_bytes_written: None,
            measure_ssd_bytes_written: None,
            warmup_device_bytes_written: None,
            measure_device_bytes_written: None,
            shutdown_device_bytes_written: None,
            stats_before: vec![(0, "get_cache=1\nput_cache=2\n".into())],
            stats_after: vec![(0, "get_cache=251\nput_cache=252\n".into())],
            resp_durable: false,
            emberkv_stats_absent: false,
            info_before: None,
            info_after: None,
        };
        let text = report.render();
        assert!(
            text.contains("[params]\ncommand=ycsb\nworkload=A\nkeys=1000\nclient_connections=4\n")
        );
        assert!(text.contains("[result]\nops=500\nrequests=500\nelapsed_s=0.500000\nops_per_s=1000\np50_us=12.3\np99_us=45.6\np999_us=78.9\nerr_full=7\nerr_corrupt=0\nlatency_over_100s=0\nhit_ratio=0.7500\n"));
        assert!(text.contains(
            "hit_cache=150\nmiss_cache=50\nhit_rate_cache=0.7500\nhit_durable=0\nmiss_durable=0\nhit_rate_durable=na\n"
        ));
        assert!(text.contains(
            "[per_shard]\nshard_0_ops=300\nshard_0_ops_per_s=600\nshard_1_ops=200\nshard_1_ops_per_s=400\n"
        ));
        assert!(text.contains("[stats_before:shard=0]\nget_cache=1\nput_cache=2\n"));
        assert!(text.contains("[stats_after:shard=0]\nget_cache=251\nput_cache=252\n"));
    }

    #[test]
    fn report_renders_open_loop_pacing_and_late_starts() {
        for pacing in ["spin", "sleep"] {
            let report = RunReport {
                client_connections: 0,
                resp_durable: false,
                emberkv_stats_absent: false,
                info_before: None,
                info_after: None,
                params: vec![("mode".into(), "open".into())],
                ops: 100,
                requests: 100,
                elapsed_s: 1.0,
                ops_per_s: 100.0,
                p50_us: 10.0,
                p99_us: 20.0,
                p999_us: 30.0,
                hit_cache: 0,
                miss_cache: 0,
                hit_durable: 0,
                miss_durable: 0,
                err_full: 0,
                err_corrupt: 0,
                latency_over_100s: 0,
                cpu_time: None,
                pacing: Some(pacing),
                late_starts: Some(3),
                shard_ops: Vec::new(),
                warmup_windows: Vec::new(),
                measure_windows: Vec::new(),
                warmup_elapsed_s: 0.0,
                warmup_stable_spread_pct: None,
                warmup_ssd_bytes_written: None,
                measure_ssd_bytes_written: None,
                warmup_device_bytes_written: None,
                measure_device_bytes_written: None,
                shutdown_device_bytes_written: None,
                stats_before: Vec::new(),
                stats_after: Vec::new(),
            };
            let text = report.render();
            assert!(text.contains(&format!("pacing={pacing}\nlate_starts=3\n")));
        }
    }

    #[test]
    fn report_renders_cpu_time_and_ops_per_cpu_s() {
        let report = RunReport {
            client_connections: 0,
            resp_durable: false,
            emberkv_stats_absent: false,
            info_before: None,
            info_after: None,
            params: vec![("shards".into(), "8".into())],
            ops: 250_000,
            requests: 250_000,
            elapsed_s: 1.0,
            ops_per_s: 250_000.0,
            p50_us: 10.0,
            p99_us: 20.0,
            p999_us: 30.0,
            hit_cache: 0,
            miss_cache: 0,
            hit_durable: 250_000,
            miss_durable: 0,
            err_full: 0,
            err_corrupt: 0,
            latency_over_100s: 0,
            cpu_time: Some(CpuTime {
                user_us: 1_250_000,
                sys_us: 750_000,
            }),
            pacing: None,
            late_starts: None,
            shard_ops: Vec::new(),
            warmup_windows: Vec::new(),
            measure_windows: Vec::new(),
            warmup_elapsed_s: 0.0,
            warmup_stable_spread_pct: None,
            warmup_ssd_bytes_written: None,
            measure_ssd_bytes_written: None,
            warmup_device_bytes_written: None,
            measure_device_bytes_written: None,
            shutdown_device_bytes_written: None,
            stats_before: Vec::new(),
            stats_after: Vec::new(),
        };
        let text = report.render();
        assert!(text.contains(
            "cpu_user_s=1.250000\ncpu_sys_s=0.750000\ncpu_s=2.000000\nops_per_cpu_s=125000\n"
        ));
        let zero = RunReport {
            cpu_time: Some(CpuTime {
                user_us: 0,
                sys_us: 0,
            }),
            ..report
        };
        assert!(zero.render().contains(
            "cpu_user_s=0.000000\ncpu_sys_s=0.000000\ncpu_s=0.000000\nops_per_cpu_s=na\n"
        ));
    }
}
