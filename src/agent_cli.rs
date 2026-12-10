//! CLI front ends for the agent subcommands: kill, renice, diagnose, wait,
//! actions, ports, agents.
//!
//! Exit codes: 0 success; 1 refused or failed (policy, token, protected,
//! denied, signal error, or `--fail-on` threshold reached); 2 usage error
//! (clap); 3 waiting for a human to approve in the TUI; 124 `wait` timed
//! out.

use std::io::Write;
use std::time::{Duration, Instant};

use color_eyre::Result;
use serde_json::json;

use crate::actions::{self, ActionError, ActionKind, Actor, AuditEntry, AuditLog, Guard};
use crate::config::Config;
use crate::diagnose::{self, Severity};
use crate::system::collector::Collector;
use crate::wait::Condition;

pub struct ActionArgs {
    pub pid: u32,
    pub action: ActionKind,
    pub tree: bool,
    pub confirm: Option<String>,
    pub yes: bool,
    pub json: bool,
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn print_json(v: &impl serde::Serialize) -> Result<()> {
    let mut out = std::io::stdout().lock();
    let written = serde_json::to_writer_pretty(&mut out, v)
        .map_err(std::io::Error::from)
        .and_then(|_| writeln!(out));
    match written {
        // A reader that stops early (`| head`) is a normal way to stop.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}

/// Write text output, treating a reader that stops early (`| head`) as a
/// normal way to stop.
fn emit(text: &str) -> Result<()> {
    let mut out = std::io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|_| out.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        other => Ok(other?),
    }
}

/// `1h02m`, `3m05s`, `12s`.
fn short_duration(secs: u64) -> String {
    match secs {
        s if s >= 3600 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s if s >= 60 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{s}s"),
    }
}

fn error_kind(e: &ActionError) -> &'static str {
    match e {
        ActionError::NotFound(_) => "not_found",
        ActionError::Policy(_) => "policy",
        ActionError::Token(_) => "token",
        ActionError::RateLimited(_) => "rate_limited",
        ActionError::Protected(_) => "protected",
        ActionError::AwaitingApproval(_) => "awaiting_approval",
        ActionError::Denied(_) => "denied",
    }
}

fn report_error(e: &ActionError, as_json: bool) -> Result<i32> {
    if let ActionError::AwaitingApproval(id) = e {
        if as_json {
            print_json(&json!({
                "status": "awaiting_approval",
                "approval_id": id,
                "message": e.to_string(),
            }))?;
        } else {
            eprintln!("treetop: {e}");
            eprintln!("  or wait: treetop wait --until approved:{id}");
        }
        return Ok(3);
    }
    if as_json {
        print_json(&json!({"error": {"kind": error_kind(e), "message": e.to_string()}}))?;
    } else {
        eprintln!("treetop: refused: {e}");
    }
    Ok(1)
}

/// `treetop kill` and `treetop renice`: dry run, or execute with a token.
pub fn run_action(config: &Config, args: ActionArgs) -> Result<i32> {
    let action = args.action;
    let mut collector = Collector::new();
    let snap = collector.refresh();
    let guard = Guard {
        tree: &snap.process_tree,
        policy: &config.agent,
        self_pid: std::process::id(),
    };
    let secret = actions::load_or_create_secret();
    let audit = AuditLog::from_policy(&config.agent);
    let sys = collector.system();

    if args.confirm.is_none() && !args.yes {
        // Dry run.
        let plan = match actions::plan(&guard, sys, args.pid, action, args.tree, &secret) {
            Ok(p) => p,
            Err(e) => return report_error(&e, args.json),
        };
        let root_name = snap
            .process_tree
            .processes
            .get(&args.pid)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        audit.append(&AuditEntry::planned(Actor::Cli, &plan, &root_name));
        if args.json {
            print_json(&plan)?;
            return Ok(0);
        }
        let freeing = if matches!(action, ActionKind::Renice(_)) {
            String::new()
        } else {
            format!(", freeing up to {}", mb(plan.memory_freed_bytes))
        };
        let what = match action {
            ActionKind::Renice(n) => {
                format!("renice {} process(es) to nice {n}", plan.targets.len())
            }
            _ => format!(
                "{} {} process(es){freeing}",
                action.describe(),
                plan.targets.len()
            ),
        };
        println!("DRY RUN: would {what}");
        for t in &plan.targets {
            let extra = match (&t.nice, &t.container) {
                (Some(n), _) if matches!(action, ActionKind::Renice(_)) => format!("  nice {n}"),
                (_, Some(c)) => format!("  container {c}"),
                _ => String::new(),
            };
            println!(
                "  {:>7}  {:<24} {:>10}{extra}",
                t.pid,
                t.name,
                mb(t.memory_bytes)
            );
        }
        for b in &plan.blocked {
            println!("  {:>7}  {:<24} skipped: {}", b.pid, b.name, b.reason);
        }
        for n in &plan.notes {
            println!("\nNote: {n}");
        }
        match (&plan.policy_error, &plan.token) {
            (Some(err), _) => println!("\nNot allowed: {err}"),
            (None, Some(tok)) => {
                let tree = if args.tree { " --tree" } else { "" };
                let pid = args.pid;
                let cmd = match action {
                    ActionKind::Terminate => format!("kill {pid}"),
                    ActionKind::Kill => format!("kill {pid} --signal kill"),
                    ActionKind::Renice(n) => format!("renice {pid} --nice {n}"),
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let left = plan.expires_at_unix.saturating_sub(now);
                println!("\nTo execute within {left}s:\n  treetop {cmd}{tree} --confirm {tok}");
                if config.agent.needs_approval() {
                    println!(
                        "Execution then waits for your approval in the treetop TUI (press a, then y or n)."
                    );
                }
            }
            (None, None) => println!("\nNothing to do."),
        }
        return Ok(0);
    }

    match actions::execute(
        &guard,
        sys,
        args.pid,
        action,
        args.tree,
        args.confirm.as_deref(),
        &secret,
        &audit,
        Actor::Cli,
    ) {
        Ok(result) => {
            let code = if result.failed == 0 { 0 } else { 1 };
            if args.json {
                print_json(&result)?;
            } else {
                for o in &result.outcomes {
                    let mark = if o.ok { "ok  " } else { "FAIL" };
                    println!("{mark} {:>7} {:<24} {}", o.pid, o.name, o.message);
                }
                if matches!(action, ActionKind::Renice(_)) {
                    println!("{} succeeded, {} failed", result.succeeded, result.failed);
                } else {
                    println!(
                        "{} succeeded, {} failed, up to {} freed",
                        result.succeeded,
                        result.failed,
                        mb(result.memory_freed_bytes)
                    );
                }
            }
            Ok(code)
        }
        Err(e) => report_error(&e, args.json),
    }
}

pub fn diagnose(
    duration_ms: u64,
    samples: usize,
    fail_on: Option<&str>,
    as_json: bool,
) -> Result<i32> {
    let samples = samples.max(2);
    let gap = Duration::from_millis(duration_ms / (samples as u64 - 1).max(1))
        .max(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    let mut collector = Collector::new();
    let started = Instant::now();
    let mut snaps = Vec::with_capacity(samples);
    for i in 0..samples {
        if i > 0 {
            std::thread::sleep(gap);
        }
        snaps.push(collector.refresh());
    }
    let report = diagnose::analyse(
        &snaps,
        started.elapsed().as_millis() as u64,
        std::process::id(),
    );
    if as_json {
        print_json(&report)?;
    } else {
        println!(
            "status: {:?}  (memory {}% used, {} samples over {:.1}s)",
            report.status,
            report.memory_used_percent,
            report.samples,
            report.duration_ms as f64 / 1000.0
        );
        if report.findings.is_empty() {
            println!("no findings");
        }
        for f in &report.findings {
            let tag = match f.severity {
                Severity::Critical => "CRIT",
                Severity::Warning => "WARN",
                Severity::Info => "info",
                Severity::Ok => "ok",
            };
            println!("[{tag}] {:<22} {}", f.kind, f.summary);
            println!("       {:<22} -> {}", "", f.suggestion);
        }
    }
    let threshold = fail_on.and_then(Severity::parse);
    Ok(match threshold {
        Some(t) if report.status >= t => 1,
        _ => 0,
    })
}

pub fn wait(
    config: &Config,
    until: &[String],
    timeout_ms: u64,
    interval_ms: u64,
    as_json: bool,
) -> Result<i32> {
    let conds: Vec<Condition> = match until.iter().map(|u| Condition::parse(u)).collect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("treetop: invalid --until: {e}");
            return Ok(2);
        }
    };
    let interval = Duration::from_millis(interval_ms).max(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    let mut collector = Collector::new();
    let started = Instant::now();
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
    loop {
        let snap = collector.refresh();
        let entries = if conds.iter().any(|c| c.approval_id().is_some()) {
            AuditLog::from_policy(&config.agent).tail(2000)
        } else {
            Vec::new()
        };
        let decide = |id: &str| actions::decision(&entries, id);
        let status: Vec<_> = conds
            .iter()
            .map(|c| c.evaluate_with(&snap, decide))
            .collect();
        // A denied, unknown or expired request will never be approved:
        // stop now rather than wait out the timeout.
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let hopeless = conds.iter().find_map(|c| {
            let id = c.approval_id()?;
            let request = entries
                .iter()
                .rev()
                .find(|e| e.event == "awaiting_approval" && e.approval_id.as_deref() == Some(id));
            match (decide(id), request) {
                (Some(false), _) => Some(("denied", c)),
                (Some(true), _) => None,
                (None, None) => Some(("unknown", c)),
                (None, Some(r)) if r.expires_at_unix.is_some_and(|x| x < now_unix) => {
                    Some(("expired", c))
                }
                (None, Some(_)) => None,
            }
        });
        if let Some((why, c)) = hopeless {
            if as_json {
                print_json(&json!({"met": false, why: c.text, "conditions": status}))?;
            } else {
                let what = match why {
                    "unknown" => "no approval request with this id",
                    "expired" => "the request expired before anyone decided",
                    _ => "denied",
                };
                println!("{what}: {}", c.text);
            }
            return Ok(1);
        }
        let all = status.iter().all(|s| s.met);
        let elapsed = started.elapsed().as_millis() as u64;
        let timed_out = !all && timeout_ms > 0 && elapsed >= timeout_ms;
        if all || timed_out {
            if as_json {
                print_json(&json!({
                    "met": all,
                    "timed_out": timed_out,
                    "elapsed_ms": elapsed,
                    "conditions": status,
                }))?;
            } else {
                let head = if all { "met" } else { "timed out" };
                let now: Vec<String> = status.iter().map(|s| s.current.clone()).collect();
                println!(
                    "{head} after {:.1}s: {}",
                    elapsed as f64 / 1000.0,
                    now.join("; ")
                );
            }
            return Ok(if all { 0 } else { 124 });
        }
        std::thread::sleep(interval);
    }
}

pub fn list_actions(config: &Config, limit: usize, as_json: bool) -> Result<i32> {
    use std::fmt::Write as _;
    let mut out = String::new();
    let audit = AuditLog::from_policy(&config.agent);
    let entries = audit.tail(limit);
    if as_json {
        print_json(&json!({
            "audit_log": audit.path,
            "agent_actions_enabled": config.agent.allow_actions,
            "entries": entries,
        }))?;
        return Ok(0);
    }
    let _ = writeln!(
        out,
        "audit log: {}  (agent actions {})",
        audit.path.display(),
        if config.agent.allow_actions {
            "enabled"
        } else {
            "disabled"
        }
    );
    if entries.is_empty() {
        let _ = writeln!(out, "no actions recorded");
    }
    let _ = writeln!(
        out,
        "{:>8}  {:<5} {:<8} {:<6} {:>7}  {:<20} {:>7}  {:>4}  {:>10}",
        "when", "actor", "event", "sig", "pid", "name", "targets", "ok", "memory"
    );
    for e in &entries {
        let _ = writeln!(
            out,
            "{:>8}  {:<5} {:<8} {:<6} {:>7}  {:<20} {:>7}  {:>4}  {:>10}",
            actions::ago(e.ts_unix),
            format!("{:?}", e.actor).to_lowercase(),
            if e.event == "awaiting_approval" {
                "awaiting"
            } else {
                e.event.as_str()
            },
            e.action.policy_name(),
            e.root_pid,
            e.root_name.chars().take(20).collect::<String>(),
            e.targets,
            if e.event == "planned" {
                "-".to_string()
            } else {
                e.succeeded.to_string()
            },
            mb(e.memory_bytes)
        );
    }
    emit(&out)?;
    Ok(0)
}

/// `treetop agents`: one row per coding-agent tree.
pub fn agents(as_json: bool) -> Result<i32> {
    use std::fmt::Write as _;
    let mut collector = Collector::new();
    collector.refresh();
    // CPU % needs two samples.
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(500)));
    let snap = collector.refresh();
    let rows = crate::export::agent_usage(&snap);
    if as_json {
        print_json(&json!({ "agents": rows }))?;
        return Ok(0);
    }
    if rows.is_empty() {
        emit("no coding agents running\n")?;
        return Ok(0);
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<20} {:>7} {:>7} {:>5}  {:>9} {:>9} {:>8} {:>6}  roles / ports",
        "agent", "pid", "uptime", "procs", "memory", "peak", "cpu time", "cpu%"
    );
    for r in &rows {
        let mut roles: Vec<String> = r
            .roles
            .iter()
            .filter(|x| x.role != "agent" && x.role != "other")
            .map(|x| format!("{} {}", x.process_count, x.role.replace('_', " ")))
            .collect();
        if !r.listening_ports.is_empty() {
            let ports: Vec<String> = r.listening_ports.iter().map(|p| format!(":{p}")).collect();
            roles.push(ports.join(" "));
        }
        let _ = writeln!(
            out,
            "{:<20} {:>7} {:>7} {:>5}  {:>9} {:>9} {:>8} {:>6.1}  {}",
            r.agent.chars().take(20).collect::<String>(),
            r.root_pid,
            r.uptime_secs
                .map(short_duration)
                .unwrap_or_else(|| "-".into()),
            r.process_count,
            mb(r.memory_bytes),
            mb(r.peak_memory_bytes),
            crate::format::format_cpu_time(r.cpu_time_ms),
            r.cpu_percent,
            roles.join(", ")
        );
        if r.busiest_pid != r.root_pid && r.cpu_percent >= 50.0 {
            let _ = writeln!(
                out,
                "{:<20} busiest: {} [{}]",
                "", r.busiest_name, r.busiest_pid
            );
        }
    }
    emit(&out)?;
    Ok(0)
}

pub fn ports(port: Option<u16>, as_json: bool) -> Result<i32> {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut collector = Collector::new();
    let snap = collector.refresh();
    let rows = crate::export::port_rows(&snap, port);
    let code = if port.is_some() && rows.is_empty() {
        1
    } else {
        0
    };
    if as_json {
        print_json(&json!({ "port": port, "listening": rows }))?;
        return Ok(code);
    }
    if rows.is_empty() {
        match port {
            Some(p) => {
                let _ = writeln!(out, "nothing visible is listening on port {p}");
            }
            None => {
                let _ = writeln!(out, "no listening sockets visible");
            }
        }
        emit(&out)?;
        return Ok(code);
    }
    let _ = writeln!(
        out,
        "{:>6}  {:<5} {:<16} {:>7}  {:<16} {:<24} {:>9}",
        "port", "proto", "address", "pid", "name", "app / role", "memory"
    );
    for r in &rows {
        let proto = match r.protocol {
            crate::system::ports::Protocol::Tcp => "tcp",
            crate::system::ports::Protocol::Udp => "udp",
        };
        let mut what = r.app.clone();
        if let Some(role) = r.role {
            what = format!(
                "{what} ({})",
                serde_json::to_value(role)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default()
            );
        }
        if let Some(c) = &r.container {
            what = format!("{what} [{}]", c.label());
        }
        let _ = writeln!(
            out,
            "{:>6}  {:<5} {:<16} {:>7}  {:<16} {:<24} {:>9}",
            r.port,
            proto,
            r.address,
            r.pid,
            r.name.chars().take(16).collect::<String>(),
            what,
            mb(r.memory_bytes)
        );
    }
    emit(&out)?;
    Ok(code)
}
