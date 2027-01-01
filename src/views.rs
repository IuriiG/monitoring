//! The messages of the bot, in the HTML that Telegram understands. Everything that comes from outside
//! (names, texts of jobs, processes) is escaped.

use std::fmt::Write;

use crate::{
    checks::{self, CheckState},
    config::{Check, Metric},
    core::{Core, stamp},
    metrics::{Disk, Process, Snapshot},
};

const GIB: f64 = 1_073_741_824.0;

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn value_text(metric: Metric, value: f64) -> String {
    match metric {
        Metric::LoadPerCpu => format!("{value:.2} per core"),
        _ => format!("{value:.0}%"),
    }
}

/// 75 -> "1m", 3700 -> "1h 1m", 200000 -> "2d 7h".
pub fn span(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d {}h", s / 86400, s % 86400 / 3600),
    }
}

fn ago(at: f64, now: f64) -> String {
    format!("{} ago", span(now - at))
}

fn bar(percent: f64) -> String {
    // Eight blocks: a line of the table then fits on a phone.
    let full = ((percent / 12.5).round() as usize).min(8);
    format!("{}{}", "█".repeat(full), "░".repeat(8 - full))
}

/// One line of the resource table. The mark shows that an alert of this kind is active.
fn row(table: &mut String, label: &str, percent: Option<f64>, note: &str, alert: bool) {
    let mark = if alert { " ⚠" } else { "" };
    let _ = match percent {
        Some(p) => writeln!(table, "{label:<7}{} {p:>3.0}%{mark}{note}", bar(p)),
        None => writeln!(table, "{label:<7}cannot be read{mark}"),
    };
}

fn firing(core: &Core, metric: Metric, path: Option<&str>) -> bool {
    core.config.thresholds.iter().any(|rule| {
        rule.metric == metric && rule.path.as_deref() == path && core.rule_state(&rule.name).is_some_and(|s| s.firing)
    })
}

fn resources(core: &Core, snapshot: &Snapshot) -> String {
    let mut table = String::new();
    let alert = |metric| firing(core, metric, None);
    row(&mut table, "CPU", Some(snapshot.cpu_percent), "", alert(Metric::CpuPercent));
    let size = |used: u64, total: u64| format!("  {:.1}/{:.1}G", used as f64 / GIB, total as f64 / GIB);
    let memory = &snapshot.memory;
    let note = size(memory.used_bytes, memory.total_bytes);
    row(&mut table, "Memory", Some(memory.percent), &note, alert(Metric::MemoryPercent));
    let swap = &snapshot.swap;
    if swap.total_bytes > 0 {
        let note = size(swap.used_bytes, swap.total_bytes);
        row(&mut table, "Swap", Some(swap.percent), &note, alert(Metric::SwapPercent));
    }
    for Disk { path, percent, inode_percent, free_bytes } in &snapshot.disks {
        if path != "/" {
            let _ = writeln!(table, "{}:", escape(path));
        }
        let note = free_bytes.map(|free| format!("  {:.0}G free", free / GIB)).unwrap_or_default();
        row(&mut table, "Disk", *percent, &note, firing(core, Metric::DiskPercent, Some(path)));
        row(&mut table, "Inodes", *inode_percent, "", firing(core, Metric::InodePercent, Some(path)));
    }
    let mut text = format!("<pre>{}</pre>", table.trim_end());
    if let Some([one, five, fifteen]) = snapshot.load {
        let mark = if firing(core, Metric::LoadPerCpu, None) { " ⚠" } else { "" };
        let _ = write!(text, "\nLoad {one:.2} · {five:.2} · {fifteen:.2} on {} cores{mark}", snapshot.cores);
    }
    if let Some(up) = snapshot.uptime_seconds {
        let _ = write!(text, "\nUp {}", span(up as f64));
    }
    text
}

/// One line for each thing that is wrong now.
pub fn active_alerts(core: &Core, now: f64) -> Vec<String> {
    let mut lines = Vec::new();
    for rule in &core.config.thresholds {
        if let Some(state) = core.rule_state(&rule.name).filter(|s| s.firing) {
            let limit = value_text(rule.metric, rule.above);
            let since = span(now - state.since.unwrap_or(now));
            lines.push(format!("🔴 <b>{}</b> above {limit} for {since}", escape(&rule.name)));
        }
    }
    for unit in &core.config.services {
        if let Some(state) = core.service_state(unit).filter(|s| *s != "active") {
            lines.push(format!("🔴 service <b>{}</b> is {}", escape(unit), escape(state)));
        }
    }
    for check in core.all_checks() {
        let state = core.check_state(&check.name);
        if checks::describe(&state, now) == "down" {
            let last = state.last_success.map_or("never succeeded".into(), |t| format!("last success {}", ago(t, now)));
            lines.push(format!("🔴 check <b>{}</b> is down, {last}", check.name));
        }
    }
    lines
}

fn check_counts(core: &Core, now: f64) -> String {
    let states: Vec<&str> = core.all_checks().map(|c| checks::describe(&core.check_state(&c.name), now)).collect();
    if states.is_empty() {
        return "none set up".into();
    }
    let count = |wanted: &[&str]| states.iter().filter(|s| wanted.contains(s)).count();
    [
        ("✅", count(&["up", "running"]), "ok"),
        ("🟡", count(&["late"]), "late"),
        ("🔴", count(&["down"]), "down"),
        ("⚪", count(&["new"]), "waiting"),
        ("⏸", count(&["paused"]), "paused"),
    ]
    .iter()
    .filter(|(_, n, _)| *n > 0)
    .map(|(icon, n, word)| format!("{icon} {n} {word}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

/// /status and the daily report: the whole server on one screen.
pub fn status(core: &Core, snapshot: &Snapshot, now: f64) -> String {
    let alerts = active_alerts(core, now);
    let summary = match alerts.len() {
        0 => "✅ <b>All is well</b>".into(),
        1 => "🔴 <b>1 active alert</b>".into(),
        n => format!("🔴 <b>{n} active alerts</b>"),
    };
    let server = escape(&core.config.server_name);
    let mut text = format!("📊 <b>{server}</b> · {}\n{summary}", stamp(now));
    for alert in &alerts {
        let _ = write!(text, "\n{alert}");
    }
    let _ = write!(text, "\n\n{}", resources(core, snapshot));
    if !core.config.services.is_empty() {
        text += "\n\n<b>Services</b>";
        for unit in &core.config.services {
            let (icon, state) = match core.service_state(unit) {
                Some("active") => ("✅", "active"),
                Some(other) => ("🔴", other),
                None => ("⚪", "not checked yet"),
            };
            let _ = write!(text, "\n{icon} {} · {}", escape(unit), escape(state));
        }
    }
    let _ = write!(text, "\n\n<b>Jobs</b> {}", check_counts(core, now));
    if !snapshot.failed_units.is_empty() {
        text += "\n\n⚠️ <b>Failed systemd units</b>";
        for unit in &snapshot.failed_units {
            let _ = write!(text, "\n• {}", escape(unit));
        }
    }
    if snapshot.reboot_required {
        text += "\n\n♻️ An update waits for a restart of the server";
    }
    if let Some(until) = core.muted_until(now) {
        let _ = write!(text, "\n\n🔕 Alerts are muted until {}", stamp(until));
    }
    text
}

/// /alerts: what is wrong now, and the limits.
pub fn alerts(core: &Core, now: f64) -> String {
    let active = active_alerts(core, now);
    let mut text = if active.is_empty() {
        "✅ <b>No active alerts</b>".to_owned()
    } else {
        format!("<b>Active alerts</b>\n{}", active.join("\n"))
    };
    if !core.config.thresholds.is_empty() {
        text += "\n\n<b>Limits</b>";
        for rule in &core.config.thresholds {
            let path = rule.path.as_ref().map(|p| format!(" {}", escape(p))).unwrap_or_default();
            let wait = match rule.for_.0 {
                0 => String::new(),
                s => format!(" for {}", span(s as f64)),
            };
            let limit = value_text(rule.metric, rule.above);
            let _ = write!(text, "\n• {}{path}: above {limit}{wait}", escape(&rule.name));
        }
    }
    text
}

fn check_line(check: &Check, state: &CheckState, now: f64) -> String {
    let status = checks::describe(state, now);
    let mut parts = Vec::new();
    if let Some(started) = state.started.filter(|_| status == "running") {
        parts.push(format!("started {}", ago(started, now)));
    }
    match state.last_success {
        Some(last) => parts.push(format!("ok {}", ago(last, now))),
        None if status == "down" => parts.push("never succeeded".into()),
        None => {}
    }
    match (status, state.due) {
        ("up" | "new", Some(due)) => parts.push(format!("next in {}", span(due - now))),
        ("late", Some(due)) => parts.push(format!("down in {}", span(due + check.grace.0 as f64 - now))),
        _ => {}
    }
    let details = if parts.is_empty() { String::new() } else { format!(" — {}", parts.join(", ")) };
    format!("<b>{}</b>{details}", check.name)
}

/// /checks: the jobs, the worst first. With a filter only the names that contain it.
pub fn checks(core: &Core, filter: Option<&str>, now: f64) -> String {
    let mut found: Vec<(&Check, CheckState)> = core
        .all_checks()
        .filter(|c| filter.is_none_or(|f| c.name.contains(f)))
        .map(|c| (c, core.check_state(&c.name)))
        .collect();
    if found.is_empty() {
        return "No jobs are set up. Add them to <code>checks</code> in the file, or through the API.".into();
    }
    found.sort_by(|a, b| a.0.name.cmp(&b.0.name));
    let mut text = format!("<b>Jobs</b> {}", check_counts(core, now));
    let groups = [
        ("down", "🔴 Down"),
        ("late", "🟡 Late"),
        ("running", "▶️ Running"),
        ("up", "✅ Up"),
        ("new", "⚪ Waiting for the first signal"),
        ("paused", "⏸ Paused"),
    ];
    for (status, title) in groups {
        let lines: Vec<String> = found
            .iter()
            .filter(|(_, state)| checks::describe(state, now) == status)
            .map(|(check, state)| check_line(check, state, now))
            .collect();
        if !lines.is_empty() {
            let _ = write!(text, "\n\n<b>{title}</b>\n{}", lines.join("\n"));
        }
    }
    text
}

/// /check NAME: one job with its newest signals.
pub fn check(core: &Core, name: &str, now: f64) -> String {
    let Some(check) = core.find_check(name) else {
        return format!("There is no job named {}. See /checks.", escape(name));
    };
    let state = core.check_state(name);
    let mut text = format!("<b>{}</b> · {}", check.name, checks::describe(&state, now));
    if let Some(api) = core.api_check(name) {
        for extra in [&api.desc, &api.tags] {
            if !extra.is_empty() {
                let _ = write!(text, "\n<i>{}</i>", escape(extra));
            }
        }
    }
    let _ = match (&check.cron, check.period) {
        (Some(cron), _) => write!(text, "\nSchedule <code>{}</code> {}", escape(cron), escape(&check.timezone)),
        (None, period) => write!(text, "\nEvery {}", span(period.unwrap_or_default().0 as f64)),
    };
    let _ = write!(text, ", grace {}", span(check.grace.0 as f64));
    if let Some(last) = state.last_success {
        let _ = write!(text, "\nLast success {} ({})", stamp(last), ago(last, now));
    }
    if !state.log.is_empty() {
        let _ = write!(text, "\n\n<b>Signals</b> ({} in total)", state.n_pings);
        for ping in state.log.iter().rev() {
            let signal = match ping.signal {
                checks::Signal::Success => "✅ success",
                checks::Signal::Start => "▶️ start",
                checks::Signal::Fail => "🔴 fail",
                checks::Signal::Log => "📝 log",
            };
            let _ = write!(text, "\n{signal} · {}", ago(ping.at, now));
        }
    }
    text
}

/// /history: the newest alerts and recoveries.
pub fn history(core: &Core, now: f64) -> String {
    if core.history().is_empty() {
        return "Nothing has happened yet.".into();
    }
    let mut text = "<b>Newest events</b>".to_owned();
    for entry in core.history().iter().rev().take(15) {
        // Only the first line: the output of a failed job is in the alert itself.
        let first = entry.text.lines().next().unwrap_or_default();
        let _ = write!(text, "\n<i>{}</i>\n{first}", ago(entry.at, now));
    }
    text
}

/// /top: the processes that use the most.
pub fn top(processes: &mut [Process]) -> String {
    let short = |name: &str| escape(&name.chars().take(18).collect::<String>());
    processes.sort_by_key(|p| std::cmp::Reverse(p.memory_bytes));
    let mut text = "<b>Most memory</b>\n<pre>".to_owned();
    for p in processes.iter().take(6) {
        let _ = writeln!(text, "{:>6.0} MB  {}", p.memory_bytes as f64 / 1_048_576.0, short(&p.name));
    }
    processes.sort_by(|a, b| b.cpu_percent.total_cmp(&a.cpu_percent));
    text += "</pre>\n<b>Most CPU</b> (of one core)\n<pre>";
    for p in processes.iter().take(6) {
        let _ = writeln!(text, "{:>5.1}%  {}", p.cpu_percent, short(&p.name));
    }
    text + "</pre>"
}

/// Splits a long message between lines, without cutting a tag or a table in two.
pub fn pages(text: &str, limit: usize) -> Vec<String> {
    let mut pages = Vec::new();
    let mut page = String::new();
    let mut in_table = false;
    for line in text.lines() {
        if !page.is_empty() && page.chars().count() + line.chars().count() + 14 > limit {
            if in_table {
                page += "</pre>";
            }
            pages.push(std::mem::take(&mut page));
            if in_table {
                page += "<pre>";
            }
        }
        if !page.is_empty() && page != "<pre>" {
            page.push('\n');
        }
        page += line;
        // The last tag of the line says whether a table stays open.
        match (line.rfind("<pre>"), line.rfind("</pre>")) {
            (Some(open), close) if close.is_none_or(|c| c < open) => in_table = true,
            (_, Some(_)) => in_table = false,
            _ => {}
        }
    }
    pages.push(page);
    pages
}

/// The text without tags, if Telegram refuses the formatted one.
pub fn plain(html: &str) -> String {
    let mut text = html.to_owned();
    for tag in ["<b>", "</b>", "<i>", "</i>", "<pre>", "</pre>", "<code>", "</code>"] {
        text = text.replace(tag, "");
    }
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// /help: what the monitor does on this server, and the commands.
pub fn help(core: &Core) -> String {
    let config = &core.config;
    let jobs = core.all_checks().count();
    let report = match &config.report {
        Some(cron) => format!("on schedule <code>{}</code> ({})", escape(cron), escape(&config.report_timezone)),
        None => "off".into(),
    };
    format!(
        "🤖 <b>Resource monitor of {}</b>\n\n\
         <b>I send a message by myself when</b>\n\
         • CPU, memory, disk or another resource crosses its limit, and when it is normal again\n\
         • a watched service stops\n\
         • a job reports a failure, or does not report in time\n\
         • the server was restarted\n\n\
         <b>Ask me</b>\n\
         /status – the whole server on one screen\n\
         /alerts – what is wrong now, and the limits\n\
         /checks – all jobs; /checks backup filters\n\
         /check NAME – one job with its signals\n\
         /history – newest alerts and recoveries\n\
         /top – what uses the most memory and CPU\n\
         /help – this text\n\n\
         <b>Tell me</b>\n\
         /mute 2h – hold alerts (at most 7d)\n\
         /unmute – send alerts again\n\
         /pause NAME – stop expecting a job\n\
         /resume NAME – expect it again\n\n\
         <b>Now</b>: {} limits · {} services · {jobs} jobs · daily report {report}",
        escape(&config.server_name),
        config.thresholds.len(),
        config.services.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{checks::Signal, core::tests::core};

    #[test]
    fn spans_and_bars() {
        for (seconds, text) in [(5.0, "5s"), (75.0, "1m"), (3700.0, "1h 1m"), (200_000.0, "2d 7h")] {
            assert_eq!(span(seconds), text);
        }
        assert_eq!(bar(49.0), "████░░░░");
        assert_eq!(bar(250.0), "████████");
    }

    #[test]
    fn outside_texts_are_escaped() {
        let mut core = core("escape");
        core.ping("job", Signal::Fail, "<b>&boom", false, 0.0);
        let message = core.pending(0.0).remove(0).text;
        assert!(message.contains("&lt;b&gt;&amp;boom"), "{message}");
        assert!(plain(&message).contains("<b>&boom"));
    }

    #[test]
    fn views_show_jobs_and_alerts() {
        let mut core = core("views");
        assert!(status(&core, &Snapshot::default(), 0.0).contains("All is well"));
        assert!(checks(&core, None, 0.0).contains("Waiting"));
        core.ping("job", Signal::Fail, "", false, 0.0);
        core.measure(&[Some(99.0)], 0.0);
        core.measure(&[Some(99.0)], 60.0);
        let text = status(&core, &Snapshot::default(), 100.0);
        assert!(text.contains("2 active alerts") && text.contains("🔴 1 down"), "{text}");
        assert!(checks(&core, None, 100.0).contains("🔴 Down"));
        assert!(checks(&core, Some("nothing"), 100.0).contains("No jobs"));
        assert!(check(&core, "job", 100.0).contains("🔴 fail"));
        assert!(alerts(&core, 100.0).contains("above 90% for 1m"));
        assert!(history(&core, 100.0).contains("reported a failure"));
        assert!(help(&core).contains("1 limits · 1 services · 1 jobs · daily report off"));
    }

    #[test]
    fn long_messages_are_split_between_lines() {
        let text = format!("<pre>{}</pre>", "0123456789\n".repeat(30));
        let parts = pages(&text, 100);
        assert!(parts.len() > 3);
        for part in &parts {
            assert!(part.chars().count() <= 100, "{}", part.len());
            assert!(part.starts_with("<pre>") && part.ends_with("</pre>"), "{part}");
        }
    }
}
