//! Reads the resources of this server.

use std::{process::Stdio, time::Duration};

use sysinfo::System;
use tokio::{process::Command, time::timeout};
use tracing::warn;

use crate::config::{Config, Metric, Threshold};

const GIB: f64 = 1_073_741_824.0;

struct Filesystem {
    percent: f64,
    inode_percent: f64,
    free_bytes: f64,
}

/// Percentages as `df` shows them: of the space that normal users can use.
fn filesystem(path: &str) -> Option<Filesystem> {
    let stat = rustix::fs::statvfs(path).inspect_err(|e| warn!("cannot read {path}: {e}")).ok()?;
    let percent = |total: u64, free: u64, available: u64| {
        let used = total.saturating_sub(free) as f64;
        let usable = used + available as f64;
        if usable > 0.0 { 100.0 * used / usable } else { 0.0 }
    };
    Some(Filesystem {
        percent: percent(stat.f_blocks, stat.f_bfree, stat.f_bavail),
        inode_percent: percent(stat.f_files, stat.f_ffree, stat.f_favail),
        free_bytes: stat.f_bavail as f64 * stat.f_frsize as f64,
    })
}

fn percent_of(part: u64, total: u64) -> f64 {
    if total > 0 { 100.0 * part as f64 / total as f64 } else { 0.0 }
}

/// Keeps what the CPU average needs from one reading to the next.
pub struct Sampler(System);

impl Sampler {
    pub fn new() -> Result<Self, String> {
        let mut system = System::new().map_err(|e| format!("cannot read this system: {e}"))?;
        system.refresh_cpu_usage(); // the first reading only starts the measurement
        Ok(Self(system))
    }

    fn refresh(&mut self) {
        self.0.refresh_cpu_usage();
        self.0.refresh_memory();
    }

    fn read(&self, rule: &Threshold) -> Option<f64> {
        let memory = &self.0;
        let path = rule.path.as_deref().unwrap_or("/");
        Some(match rule.metric {
            Metric::CpuPercent => f64::from(memory.global_cpu_usage()),
            Metric::MemoryPercent => {
                let total = memory.total_memory();
                percent_of(total.saturating_sub(memory.available_memory()), total)
            }
            Metric::SwapPercent => percent_of(memory.used_swap(), memory.total_swap()),
            Metric::LoadPerCpu => System::load_average().ok()?.five / memory.cpus().len().max(1) as f64,
            Metric::DiskPercent => filesystem(path)?.percent,
            Metric::InodePercent => filesystem(path)?.inode_percent,
        })
    }

    /// One value for each threshold. The CPU value is the average since the previous call.
    pub fn sample(&mut self, rules: &[Threshold]) -> Vec<Option<f64>> {
        self.refresh();
        rules.iter().map(|rule| self.read(rule)).collect()
    }
}

/// The resource lines of the status message.
pub async fn overview(config: &Config) -> Vec<String> {
    // Its own sampler, so this does not shorten the time over which the alerts average the CPU.
    let mut sampler = match Sampler::new() {
        Ok(sampler) => sampler,
        Err(e) => return vec![e],
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    sampler.refresh();
    let system = &sampler.0;
    let total = system.total_memory();
    let used = total.saturating_sub(system.available_memory());
    let mut lines = vec![
        format!("CPU: {:.0}% of {} cores", system.global_cpu_usage(), system.cpus().len()),
        format!("Memory: {:.0}% ({:.1} of {:.1} GiB)", percent_of(used, total), used as f64 / GIB, total as f64 / GIB),
        format!(
            "Swap: {:.0}% of {:.1} GiB",
            percent_of(system.used_swap(), system.total_swap()),
            system.total_swap() as f64 / GIB
        ),
    ];
    if let Ok(load) = System::load_average() {
        lines.insert(1, format!("Load: {:.2} {:.2} {:.2}", load.one, load.five, load.fifteen));
    }
    let mut paths: Vec<&str> = config.thresholds.iter().filter_map(|r| r.path.as_deref()).collect();
    paths.push("/");
    paths.sort_unstable();
    paths.dedup();
    for path in paths {
        lines.push(match filesystem(path) {
            Some(disk) => format!(
                "Disk {path}: {:.0}% ({:.1} GiB free), inodes {:.0}%",
                disk.percent,
                disk.free_bytes / GIB,
                disk.inode_percent
            ),
            None => format!("Disk {path}: cannot be read"),
        });
    }
    if let Ok(up) = System::uptime() {
        lines.push(format!("Up: {}d {}h {}m", up / 86400, up % 86400 / 3600, up % 3600 / 60));
    }
    lines
}

/// systemd units with their state: "active", "inactive", "failed", ... or "unknown".
pub async fn service_states(units: &[String]) -> Vec<(String, String)> {
    let mut states = Vec::new();
    for unit in units {
        let command =
            Command::new("systemctl").args(["is-active", "--", unit]).stderr(Stdio::null()).kill_on_drop(true).output();
        let state = match timeout(Duration::from_secs(10), command).await {
            Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            _ => {
                warn!("cannot ask systemd about {unit}");
                String::new()
            }
        };
        states.push((unit.clone(), if state.is_empty() { "unknown".into() } else { state }));
    }
    states
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn real_values_can_be_read() {
        let config = Config::parse(
            "telegram: {chat_ids: [1]}\nthresholds:\n\
             - {name: a, metric: cpu_percent, above: 1}\n\
             - {name: b, metric: memory_percent, above: 1}\n\
             - {name: c, metric: swap_percent, above: 1}\n\
             - {name: d, metric: load_per_cpu, above: 1}\n\
             - {name: e, metric: disk_percent, path: /, above: 1}\n\
             - {name: f, metric: inode_percent, path: /does/not/exist, above: 1}",
            false,
        )
        .unwrap();
        let values = Sampler::new().unwrap().sample(&config.thresholds);
        assert!(values[..5].iter().all(Option::is_some), "{values:?}");
        assert!(values[1].unwrap() > 0.0 && values[4].unwrap() > 0.0);
        assert_eq!(values[5], None);
        assert!(overview(&config).await.iter().any(|l| l.starts_with("Memory:")));
    }
}
