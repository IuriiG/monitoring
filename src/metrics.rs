//! Reads the resources of this server.

use std::{process::Stdio, time::Duration};

use serde::Serialize;
use sysinfo::{ProcessesToUpdate, System};
use tokio::{process::Command, time::timeout};
use tracing::warn;

use crate::config::{Config, Metric, Threshold};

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

#[derive(Debug, Default, Serialize)]
pub struct Usage {
    pub percent: f64,
    pub used_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct Disk {
    pub path: String,
    /// None: cannot be read.
    pub percent: Option<f64>,
    pub inode_percent: Option<f64>,
    pub free_bytes: Option<f64>,
}

/// The resources of this server at one moment, for /status and the API.
#[derive(Debug, Default, Serialize)]
pub struct Snapshot {
    pub cpu_percent: f64,
    pub cores: usize,
    /// 1, 5 and 15 minutes.
    pub load: Option<[f64; 3]>,
    pub memory: Usage,
    pub swap: Usage,
    pub disks: Vec<Disk>,
    pub uptime_seconds: Option<u64>,
    /// Ubuntu and Debian ask for this after some updates.
    pub reboot_required: bool,
    /// systemd units in the state "failed", also those that are not watched.
    pub failed_units: Vec<String>,
}

pub async fn snapshot(config: &Config) -> Snapshot {
    let mut snapshot = Snapshot {
        reboot_required: std::path::Path::new("/var/run/reboot-required").exists(),
        failed_units: failed_units().await,
        uptime_seconds: System::uptime().ok(),
        load: System::load_average().ok().map(|l| [l.one, l.five, l.fifteen]),
        ..Snapshot::default()
    };
    // Its own sampler, so this does not shorten the time over which the alerts average the CPU.
    if let Ok(mut sampler) = Sampler::new() {
        tokio::time::sleep(Duration::from_millis(500)).await;
        sampler.refresh();
        let system = &sampler.0;
        let usage = |used, total| Usage { percent: percent_of(used, total), used_bytes: used, total_bytes: total };
        snapshot.cpu_percent = f64::from(system.global_cpu_usage());
        snapshot.cores = system.cpus().len();
        let total = system.total_memory();
        snapshot.memory = usage(total.saturating_sub(system.available_memory()), total);
        snapshot.swap = usage(system.used_swap(), system.total_swap());
    }
    let mut paths: Vec<&str> = config.thresholds.iter().filter_map(|r| r.path.as_deref()).collect();
    paths.push("/");
    paths.sort_unstable();
    paths.dedup();
    snapshot.disks = paths
        .into_iter()
        .map(|path| {
            let found = filesystem(path);
            Disk {
                path: path.into(),
                percent: found.as_ref().map(|d| d.percent),
                inode_percent: found.as_ref().map(|d| d.inode_percent),
                free_bytes: found.as_ref().map(|d| d.free_bytes),
            }
        })
        .collect();
    snapshot
}

async fn failed_units() -> Vec<String> {
    let command = Command::new("systemctl")
        .args(["list-units", "--state=failed", "--plain", "--no-legend", "--no-pager"])
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    match timeout(Duration::from_secs(10), command).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .take(20)
            .map(Into::into)
            .collect(),
        _ => Vec::new(),
    }
}

pub struct Process {
    pub name: String,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
}

/// All processes, without their command lines: those can hold passwords.
pub async fn processes() -> Vec<Process> {
    let Ok(mut system) = System::new() else { return Vec::new() };
    system.refresh_processes(ProcessesToUpdate::All, true);
    tokio::time::sleep(Duration::from_secs(1)).await;
    system.refresh_processes(ProcessesToUpdate::All, true);
    let processes = system.processes().values().filter(|p| p.thread_kind().is_none());
    processes
        .map(|p| Process {
            name: p.name().to_string_lossy().into_owned(),
            cpu_percent: f64::from(p.cpu_usage()),
            memory_bytes: p.memory(),
        })
        .collect()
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
        let snapshot = snapshot(&config).await;
        assert!(snapshot.memory.total_bytes > 0 && snapshot.cores > 0);
        assert!(processes().await.iter().any(|p| p.memory_bytes > 0));
    }
}
