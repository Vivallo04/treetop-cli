//! Model Context Protocol server over stdio (`treetop mcp`).
//!
//! Newline-delimited JSON-RPC 2.0. Inspection tools are read-only. The
//! two action tools follow plan -> confirm: `plan_action` is a dry run that
//! returns a short-lived token, and `execute_action` needs that token plus
//! `allow_actions = true` under [agent] in the user's config. Command lines
//! are omitted unless a tool call asks for them, because they can contain
//! tokens or other secrets.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use color_eyre::Result;
use serde_json::{Value, json};

use crate::actions::{self, ActionKind, Actor, AuditEntry, AuditLog, Guard};
use crate::config::Config;
use crate::export::{ExportOptions, ExportSort, JsonSnapshot};
use crate::system::collector::Collector;
use crate::system::grouping::{self, GroupBy};
use crate::system::snapshot::SystemSnapshot;

const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "treetop reports live process and memory data. Start with \
system_overview, then drill down with top_processes, list_groups, find_processes, \
process_detail and process_tree; find_port answers \"what is on :3000?\". Memory is resident set size in bytes. \
`subtree_memory_bytes` includes descendants. Groups of kind `agent` are a coding agent \
plus everything it spawned. Command lines are omitted unless include_command is true. \
To stop a process: plan_action first (a dry run that shows targets, protected processes \
and memory freed, and returns a token), show the plan to the user, then execute_action with \
the token. Execution is off unless the user enabled it in their config; protected system \
processes and your own ancestors are never touched. Use diagnose for a quick health check \
and recent_actions to see what was done.";

pub fn run_stdio(config: Config) -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut server = Server::with_config(config);
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server.handle_line(&line) {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub struct Server {
    collector: Option<Collector>,
    last_refresh: Option<Instant>,
    config: Config,
    secret: Option<Vec<u8>>,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Server {
    pub fn new() -> Self {
        Self::with_config(Config::default())
    }

    pub fn with_config(config: Config) -> Self {
        Self {
            collector: None,
            last_refresh: None,
            config,
            secret: None,
        }
    }

    /// Handle one JSON-RPC message; returns the response line, if any
    /// (notifications get none).
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return Some(error_response(
                    Value::Null,
                    -32700,
                    &format!("parse error: {e}"),
                ));
            }
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        let Some(id) = id else {
            // Notification (e.g. notifications/initialized): no reply.
            return None;
        };

        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => self.call_tool(&params),
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
            Err((code, message)) => error_response(id, code, &message),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(SUPPORTED_PROTOCOLS[0]);
        let version = if SUPPORTED_PROTOCOLS.contains(&requested) {
            requested
        } else {
            SUPPORTED_PROTOCOLS[0]
        };
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "treetop", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        })
    }

    fn snapshot(&mut self) -> SystemSnapshot {
        let collector = self.collector.get_or_insert_with(|| {
            let c = Collector::new();
            // CPU needs two samples; the first call pays a short wait.
            std::thread::sleep(
                sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(250)),
            );
            c
        });
        if let Some(last) = self.last_refresh {
            let since = last.elapsed();
            if since < sysinfo::MINIMUM_CPU_UPDATE_INTERVAL {
                std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL - since);
            }
        }
        let snap = collector.refresh();
        self.last_refresh = Some(Instant::now());
        snap
    }

    fn call_tool(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing tool name".to_string()))?;
        let args = params.get("arguments").cloned().unwrap_or(json!({}));

        let outcome: Result<Value, String> = match name {
            "system_overview" => Ok(self.system_overview()),
            "top_processes" => self.top_processes(&args),
            "list_groups" => self.list_groups(&args),
            "find_processes" => self.find_processes(&args),
            "process_detail" => self.process_detail(&args),
            "process_tree" => self.process_tree(&args),
            "plan_action" => self.plan_action(&args),
            "execute_action" => self.execute_action(&args),
            "diagnose" => self.diagnose(&args),
            "recent_actions" => self.recent_actions(&args),
            "find_port" => self.find_port(&args),
            "await_approval" => self.await_approval(&args),
            "agent_usage" => self.agent_usage(&args),
            _ => return Err((-32602, format!("unknown tool: {name}"))),
        };
        Ok(match outcome {
            Ok(value) => tool_result(value, false),
            // Tool-level errors are reported in the result so the model can
            // read and recover from them.
            Err(message) => tool_result(json!({ "error": message }), true),
        })
    }

    fn system_overview(&mut self) -> Value {
        let snap = self.snapshot();
        let doc = JsonSnapshot::from_snapshot(
            &snap,
            &ExportOptions {
                top: Some(8),
                omit_command: true,
                group_by: Some(GroupBy::App),
                ..Default::default()
            },
        );
        json!({
            "system": doc.system,
            "top_groups": doc.groups,
        })
    }

    fn top_processes(&mut self, args: &Value) -> Result<Value, String> {
        let sort = parse_sort(args)?;
        let limit = arg_usize(args, "limit", 10, 200)?;
        let group_by = match args.get("group_by").and_then(Value::as_str) {
            None => None,
            Some(s) => Some(GroupBy::parse(s).ok_or("group_by must be app, user or container")?),
        };
        let snap = self.snapshot();
        let doc = JsonSnapshot::from_snapshot(
            &snap,
            &ExportOptions {
                top: Some(limit),
                sort,
                omit_command: !arg_bool(args, "include_command"),
                group_by,
                filter: None,
            },
        );
        serde_json::to_value(doc).map_err(|e| e.to_string())
    }

    fn list_groups(&mut self, args: &Value) -> Result<Value, String> {
        let by_arg = args.get("by").and_then(Value::as_str).unwrap_or("app");
        let by = GroupBy::parse(by_arg).ok_or("by must be app, user or container")?;
        let sort = parse_sort(args)?;
        let limit = arg_usize(args, "limit", 15, 200)?;
        let snap = self.snapshot();
        let doc = JsonSnapshot::from_snapshot(
            &snap,
            &ExportOptions {
                top: Some(limit),
                sort,
                omit_command: true,
                group_by: Some(by),
                filter: None,
            },
        );
        Ok(json!({ "group_by": by, "groups": doc.groups }))
    }

    fn find_processes(&mut self, args: &Value) -> Result<Value, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or("query is required")?;
        let limit = arg_usize(args, "limit", 20, 200)?;
        let snap = self.snapshot();
        let doc = JsonSnapshot::from_snapshot(
            &snap,
            &ExportOptions {
                top: Some(limit),
                filter: Some(query.to_string()),
                omit_command: !arg_bool(args, "include_command"),
                ..Default::default()
            },
        );
        Ok(json!({
            "query": query,
            "matched_process_count": doc.matched_process_count,
            "truncated": doc.truncated,
            "processes": doc.processes,
        }))
    }

    fn process_detail(&mut self, args: &Value) -> Result<Value, String> {
        let pid = arg_pid(args)?;
        let snap = self.snapshot();
        let tree = &snap.process_tree;
        let doc = JsonSnapshot::from_snapshot(
            &snap,
            &ExportOptions {
                omit_command: !arg_bool(args, "include_command"),
                ..Default::default()
            },
        );
        let process = doc
            .processes
            .into_iter()
            .find(|p| p.pid == pid)
            .ok_or(format!("no process with pid {pid}"))?;

        // Ancestors, nearest first, bounded against malformed parent links.
        let mut ancestors = Vec::new();
        let mut cur = pid;
        for _ in 0..64 {
            let Some(p) = tree.processes.get(&cur) else {
                break;
            };
            if p.ppid == cur {
                break;
            }
            let Some(parent) = tree.processes.get(&p.ppid) else {
                break;
            };
            ancestors.push(json!({ "pid": parent.pid, "name": parent.name }));
            cur = parent.pid;
        }
        let children: Vec<Value> = tree.processes[&pid]
            .children
            .iter()
            .filter_map(|c| tree.processes.get(c))
            .map(|c| json!({ "pid": c.pid, "name": c.name, "memory_bytes": c.memory_bytes }))
            .collect();
        let agent = process.agent_root_pid.map(|root| {
            let classes = grouping::classify(tree);
            let id = classes
                .get(&root)
                .and_then(|c| c.agent_id)
                .unwrap_or("agent");
            json!({ "root_pid": root, "id": id, "label": grouping::agent_label(id) })
        });
        Ok(json!({
            "process": process,
            "ancestors": ancestors,
            "children": children,
            "agent": agent,
        }))
    }

    fn process_tree(&mut self, args: &Value) -> Result<Value, String> {
        let pid = arg_pid(args)?;
        let depth = arg_usize(args, "depth", 3, 10)?;
        let snap = self.snapshot();
        let tree = &snap.process_tree;
        if !tree.processes.contains_key(&pid) {
            return Err(format!("no process with pid {pid}"));
        }
        let sizes = tree.all_subtree_sizes();
        let mut budget = 500usize;
        Ok(build_tree_node(
            tree,
            &sizes,
            pid,
            depth,
            &mut budget,
            &mut Vec::new(),
        ))
    }
}

impl Server {
    fn action_args(args: &Value) -> Result<(u32, ActionKind, bool), String> {
        let pid = arg_pid(args)?;
        // `action` is the v0.5 name; `signal` stays as an alias.
        let name = args
            .get("action")
            .or_else(|| args.get("signal"))
            .and_then(Value::as_str)
            .unwrap_or("term");
        let action = if name.eq_ignore_ascii_case("renice") {
            let nice = args
                .get("nice")
                .and_then(Value::as_i64)
                .ok_or("action=renice needs an integer `nice` (-20..=19)")?;
            if !(-20..=19).contains(&nice) {
                return Err(format!("nice must be -20..=19, got {nice}"));
            }
            ActionKind::Renice(nice as i8)
        } else {
            ActionKind::parse(name)
                .ok_or_else(|| format!("action must be term, kill or renice, got `{name}`"))?
        };
        Ok((pid, action, arg_bool(args, "include_children")))
    }

    fn secret(&mut self) -> Vec<u8> {
        self.secret
            .get_or_insert_with(actions::load_or_create_secret)
            .clone()
    }

    fn plan_action(&mut self, args: &Value) -> Result<Value, String> {
        let (pid, action, children) = Self::action_args(args)?;
        let secret = self.secret();
        let snap = self.snapshot();
        let sys = self
            .collector
            .as_ref()
            .expect("snapshot sets collector")
            .system();
        let guard = Guard {
            tree: &snap.process_tree,
            policy: &self.config.agent,
            self_pid: std::process::id(),
        };
        let plan = actions::plan(&guard, sys, pid, action, children, &secret)
            .map_err(|e| e.to_string())?;
        let name = snap
            .process_tree
            .processes
            .get(&pid)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        AuditLog::from_policy(&self.config.agent).append(&AuditEntry::planned(
            Actor::Mcp,
            &plan,
            &name,
        ));
        let mut v = serde_json::to_value(&plan).map_err(|e| e.to_string())?;
        v["next_step"] = json!(if plan.allowed
            && plan.token.is_some()
            && self.config.agent.needs_approval()
        {
            "The user approves agent actions in the treetop TUI. Call execute_action with the same pid, action (and nice), include_children and this token: it returns awaiting_approval and asks them. Then call await_approval."
        } else if plan.allowed && plan.token.is_some() {
            "Show this plan to the user. If they agree, call execute_action with the same pid, action (and nice), include_children and this token before it expires."
        } else {
            "Execution is not allowed (see policy_error). Tell the user; they can enable it under [agent] in their treetop config."
        });
        Ok(v)
    }

    fn execute_action(&mut self, args: &Value) -> Result<Value, String> {
        let (pid, action, children) = Self::action_args(args)?;
        let token = args
            .get("token")
            .and_then(Value::as_str)
            .map(str::to_string);
        let secret = self.secret();
        let snap = self.snapshot();
        let sys = self
            .collector
            .as_ref()
            .expect("snapshot sets collector")
            .system();
        let guard = Guard {
            tree: &snap.process_tree,
            policy: &self.config.agent,
            self_pid: std::process::id(),
        };
        let audit = AuditLog::from_policy(&self.config.agent);
        let result = actions::execute(
            &guard,
            sys,
            pid,
            action,
            children,
            token.as_deref(),
            &secret,
            &audit,
            Actor::Mcp,
        );
        match result {
            Ok(result) => serde_json::to_value(&result).map_err(|e| e.to_string()),
            // Not an error: the request is queued for a human.
            Err(e @ actions::ActionError::AwaitingApproval(_)) => {
                let actions::ActionError::AwaitingApproval(id) = &e else {
                    unreachable!()
                };
                Ok(json!({
                    "status": "awaiting_approval",
                    "approval_id": id,
                    "message": e.to_string(),
                    "next_step": "Tell the user you are waiting for their approval in the treetop TUI. Then call await_approval with this approval_id, and once it reports approved call execute_action again with the same arguments and token.",
                }))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Block (up to timeout_ms, max 60 s) until a human decides on an
    /// approval request in the TUI.
    fn await_approval(&mut self, args: &Value) -> Result<Value, String> {
        let id = args
            .get("approval_id")
            .and_then(Value::as_str)
            .ok_or("approval_id is required")?
            .to_string();
        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(30_000)
            .min(60_000);
        let audit = AuditLog::from_policy(&self.config.agent);
        let started = Instant::now();
        loop {
            let entries = audit.tail(2000);
            let decided = actions::decision(&entries, &id);
            let request = entries.iter().rev().find(|e| {
                e.event == "awaiting_approval" && e.approval_id.as_deref() == Some(id.as_str())
            });
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let expired = request
                .and_then(|r| r.expires_at_unix)
                .is_some_and(|x| x < now);
            let status = match decided {
                Some(true) => "approved",
                Some(false) => "denied",
                None if request.is_none() => {
                    return Err(format!("no approval request with id {id}"));
                }
                None if expired => "expired",
                None if started.elapsed() >= Duration::from_millis(timeout) => "pending",
                None => {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            };
            let next = match status {
                "approved" => "Call execute_action again with the same arguments and token.",
                "denied" => {
                    "The user declined. Do not retry this action; ask them what to do instead."
                }
                "expired" => {
                    "Nobody decided before the request expired. Plan the action again if it is still needed."
                }
                _ => {
                    "Still undecided. Call await_approval again, or tell the user it is waiting in the treetop TUI (press a)."
                }
            };
            return Ok(json!({
                "approval_id": id,
                "status": status,
                "waited_ms": started.elapsed().as_millis() as u64,
                "next_step": next,
            }));
        }
    }

    fn diagnose(&mut self, args: &Value) -> Result<Value, String> {
        let duration = args
            .get("duration_ms")
            .and_then(Value::as_u64)
            .unwrap_or(2000)
            .min(30_000);
        let started = Instant::now();
        let first = self.snapshot();
        std::thread::sleep(
            Duration::from_millis(duration).max(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL),
        );
        let second = self.snapshot();
        let report = crate::diagnose::analyse(
            &[first, second],
            started.elapsed().as_millis() as u64,
            std::process::id(),
        );
        serde_json::to_value(&report).map_err(|e| e.to_string())
    }

    fn agent_usage(&mut self, args: &Value) -> Result<Value, String> {
        let root = match args.get("agent_root_pid") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or("agent_root_pid must be a non-negative integer")?,
            ),
        };
        let snap = self.snapshot();
        let mut rows = crate::export::agent_usage(&snap);
        if let Some(pid) = root {
            rows.retain(|r| r.root_pid == pid);
            if rows.is_empty() {
                return Err(format!(
                    "no coding agent with root pid {pid}; call agent_usage without arguments to list them"
                ));
            }
        }
        Ok(json!({ "agents": rows }))
    }

    fn find_port(&mut self, args: &Value) -> Result<Value, String> {
        let port = match args.get("port") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| *n > 0)
                    .ok_or("port must be an integer from 1 to 65535")?,
            ),
        };
        if let Some(c) = self.collector.as_mut() {
            c.invalidate_scans();
        }
        let snap = self.snapshot();
        let rows = crate::export::port_rows(&snap, port);
        Ok(json!({
            "port": port,
            "listening": rows,
            "note": if rows.is_empty() && port.is_some() {
                "Nothing visible is listening on this port. Sockets of other users' processes may be hidden without elevated privileges."
            } else {
                ""
            },
        }))
    }

    fn recent_actions(&mut self, args: &Value) -> Result<Value, String> {
        let limit = arg_usize(args, "limit", 20, 200)?;
        let audit = AuditLog::from_policy(&self.config.agent);
        let entries = audit.tail(limit.max(50));
        let pending: Vec<_> = actions::pending_plans(&entries)
            .into_iter()
            .cloned()
            .collect();
        let skip = entries.len().saturating_sub(limit);
        Ok(json!({
            "agent_actions_enabled": self.config.agent.allow_actions,
            "allowed_signals": self.config.agent.allowed_signals,
            "max_actions_per_minute": self.config.agent.max_actions_per_minute,
            "pending_plans": pending,
            "entries": entries[skip..],
        }))
    }
}

fn build_tree_node(
    tree: &crate::system::process::ProcessTree,
    sizes: &std::collections::HashMap<u32, u64>,
    pid: u32,
    depth: usize,
    budget: &mut usize,
    path: &mut Vec<u32>,
) -> Value {
    let p = &tree.processes[&pid];
    *budget = budget.saturating_sub(1);
    let mut node = json!({
        "pid": p.pid,
        "name": p.name,
        "memory_bytes": p.memory_bytes,
        "subtree_memory_bytes": sizes.get(&pid).copied().unwrap_or(p.memory_bytes),
        "cpu_percent": p.cpu_percent,
    });
    if depth == 0 || p.children.is_empty() {
        if !p.children.is_empty() {
            node["children_omitted"] = json!(p.children.len());
        }
        return node;
    }
    path.push(pid);
    let mut kids: Vec<&u32> = p.children.iter().collect();
    kids.sort_by_key(|c| std::cmp::Reverse(sizes.get(c).copied().unwrap_or(0)));
    let mut children = Vec::new();
    let mut omitted = 0usize;
    for &c in kids {
        if *budget == 0 || path.contains(&c) || !tree.processes.contains_key(&c) {
            omitted += 1;
            continue;
        }
        children.push(build_tree_node(tree, sizes, c, depth - 1, budget, path));
    }
    path.pop();
    node["children"] = json!(children);
    if omitted > 0 {
        node["children_omitted"] = json!(omitted);
    }
    node
}

fn tool_result(value: Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default() }],
        "structuredContent": value,
        "isError": is_error,
    })
}

fn error_response(id: Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

fn parse_sort(args: &Value) -> Result<ExportSort, String> {
    match args.get("sort").and_then(Value::as_str) {
        None => Ok(ExportSort::Memory),
        Some(s) => {
            ExportSort::parse(s).ok_or_else(|| "sort must be memory, cpu, name, io or gpu".into())
        }
    }
}

fn arg_usize(args: &Value, key: &str, default: usize, max: usize) -> Result<usize, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_u64()
            .filter(|n| *n >= 1)
            .map(|n| (n as usize).min(max))
            .ok_or(format!("{key} must be a positive integer")),
    }
}

fn arg_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn arg_pid(args: &Value) -> Result<u32, String> {
    args.get("pid")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| "pid (integer) is required".into())
}

fn tool_definitions() -> Value {
    let sort = json!({"type": "string", "enum": ["memory", "cpu", "name", "io", "gpu"], "description": "Sort order (default memory). io = disk read+write rate, gpu = dedicated GPU memory."});
    let include_command = json!({"type": "boolean", "description": "Include full command lines (may contain secrets). Default false."});
    let read_only = json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false});
    json!([
        {
            "name": "system_overview",
            "title": "System overview",
            "description": "Memory, swap, CPU and load, plus the biggest apps and coding-agent groups. Start here.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "top_processes",
            "title": "Top processes",
            "description": "Biggest processes by memory (or CPU/name), optionally with app/user rollups.",
            "inputSchema": {"type": "object", "properties": {
                "sort": sort,
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 10"},
                "group_by": {"type": "string", "enum": ["app", "user", "container"]},
                "include_command": include_command,
            }, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "list_groups",
            "title": "List groups",
            "description": "Rollups: apps with their helper processes and coding agents with everything they spawned (by=app), or per user (by=user).",
            "inputSchema": {"type": "object", "properties": {
                "by": {"type": "string", "enum": ["app", "user", "container"], "description": "Default app. container groups Linux containers; other processes form `host`."},
                "sort": sort,
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 15"},
            }, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "find_processes",
            "title": "Find processes",
            "description": "Case-insensitive search on process name and command line.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string", "minLength": 1},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 20"},
                "include_command": include_command,
            }, "required": ["query"], "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "process_detail",
            "title": "Process detail",
            "description": "Everything about one process: stats, app, role, owning agent, ancestors and children.",
            "inputSchema": {"type": "object", "properties": {
                "pid": {"type": "integer", "minimum": 0},
                "include_command": include_command,
            }, "required": ["pid"], "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "process_tree",
            "title": "Process tree",
            "description": "Nested descendants of a process with subtree memory, largest first.",
            "inputSchema": {"type": "object", "properties": {
                "pid": {"type": "integer", "minimum": 0},
                "depth": {"type": "integer", "minimum": 1, "maximum": 10, "description": "Default 3"},
            }, "required": ["pid"], "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "await_approval",
            "title": "Wait for a human's approval",
            "description": "When execute_action returns status awaiting_approval (the user set approval = \"tui\"), wait for the user to approve or deny it in the treetop TUI. Returns approved, denied, expired or pending (timed out). After approved, call execute_action again with the same arguments and token.",
            "inputSchema": {"type": "object", "properties": {
                "approval_id": {"type": "string", "description": "approval_id from execute_action"},
                "timeout_ms": {"type": "integer", "minimum": 0, "maximum": 60000, "description": "Default 30000"},
            }, "required": ["approval_id"], "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "agent_usage",
            "title": "Coding agent usage",
            "description": "Resource use of each running coding agent (Claude Code, Codex, Cursor, Gemini CLI, ...) and everything it spawned: process count, memory now and peak, lifetime CPU time, CPU %, listening ports, the busiest descendant, and a breakdown by role (mcp_server, language_server, dev_server, llm_runtime, other). Pass agent_root_pid to show one agent.",
            "inputSchema": {"type": "object", "properties": {
                "agent_root_pid": {"type": "integer", "minimum": 0, "description": "Only this agent (agent_root_pid from other tools)"},
            }, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "find_port",
            "title": "Find port",
            "description": "Which process listens on a port (\"what is on :3000?\"), or every listening socket when port is omitted. Returns pid, name, app, role, owning agent and container.",
            "inputSchema": {"type": "object", "properties": {
                "port": {"type": "integer", "minimum": 1, "maximum": 65535},
            }, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "plan_action",
            "title": "Plan an action (dry run)",
            "description": "Dry run of terminating (action=term), force-killing (action=kill) or renicing (action=renice with nice) a process, optionally with its descendants. Changes nothing. Returns the targets (with their container, if any), protected processes that would be skipped, memory freed, notes, whether policy allows it, and a short-lived token for execute_action.",
            "inputSchema": {"type": "object", "properties": {
                "pid": {"type": "integer", "minimum": 0},
                "action": {"type": "string", "enum": ["term", "kill", "renice"], "description": "Default term"},
                "signal": {"type": "string", "enum": ["term", "kill"], "description": "Deprecated alias of action"},
                "nice": {"type": "integer", "minimum": -20, "maximum": 19, "description": "For action=renice: new niceness (higher = lower priority)"},
                "include_children": {"type": "boolean", "description": "Also stop every descendant (children first). Default false."},
            }, "required": ["pid"], "additionalProperties": false},
            "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": false, "openWorldHint": false},
        },
        {
            "name": "execute_action",
            "title": "Execute a planned action",
            "description": "Execute a plan from plan_action. Needs the plan's token and identical pid, action (and nice), and include_children. Refused if the processes changed since planning, the token expired, the user has not enabled agent actions, or the rate limit is reached. Never escalates term to kill.",
            "inputSchema": {"type": "object", "properties": {
                "pid": {"type": "integer", "minimum": 0},
                "action": {"type": "string", "enum": ["term", "kill", "renice"], "description": "Default term"},
                "signal": {"type": "string", "enum": ["term", "kill"], "description": "Deprecated alias of action"},
                "nice": {"type": "integer", "minimum": -20, "maximum": 19, "description": "For action=renice"},
                "include_children": {"type": "boolean", "description": "Default false"},
                "token": {"type": "string", "description": "Token returned by plan_action"},
            }, "required": ["pid", "token"], "additionalProperties": false},
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false},
        },
        {
            "name": "diagnose",
            "title": "Diagnose",
            "description": "Sample twice and report findings: memory and swap pressure, runaway CPU, memory growth (possible leaks), zombies, duplicate dev servers (with ports), heavy coding-agent trees, heavy containers, idle local LLM runtimes holding memory. Each finding has a severity and a suggested next step.",
            "inputSchema": {"type": "object", "properties": {
                "duration_ms": {"type": "integer", "minimum": 0, "maximum": 30000, "description": "Time between samples. Default 2000."},
            }, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "recent_actions",
            "title": "Recent actions",
            "description": "The audit log: recent planned and executed actions from agents and the TUI, pending plans, and the current agent policy.",
            "inputSchema": {"type": "object", "properties": {
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Default 20"},
            }, "additionalProperties": false},
            "annotations": read_only,
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(server: &mut Server, id: u64, method: &str, params: Value) -> Value {
        let line =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        serde_json::from_str(&server.handle_line(&line).expect("response")).unwrap()
    }

    #[test]
    fn initialize_negotiates_protocol_and_advertises_tools() {
        let mut s = Server::new();
        let r = call(
            &mut s,
            1,
            "initialize",
            json!({"protocolVersion": "2025-03-26"}),
        );
        assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r["result"]["serverInfo"]["name"], "treetop");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        let r = call(
            &mut s,
            2,
            "initialize",
            json!({"protocolVersion": "1999-01-01"}),
        );
        assert_eq!(r["result"]["protocolVersion"], SUPPORTED_PROTOCOLS[0]);
    }

    #[test]
    fn notifications_get_no_response() {
        let mut s = Server::new();
        assert!(
            s.handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .is_none()
        );
    }

    #[test]
    fn tools_are_listed_and_only_execute_is_destructive() {
        let mut s = Server::new();
        let r = call(&mut s, 1, "tools/list", json!({}));
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 13);
        for t in tools {
            let destructive = t["name"] == "execute_action";
            assert_eq!(
                t["annotations"]["readOnlyHint"], !destructive,
                "{}",
                t["name"]
            );
            assert_eq!(
                t["annotations"]["destructiveHint"], destructive,
                "{}",
                t["name"]
            );
            assert_eq!(t["inputSchema"]["type"], "object");
        }
    }

    #[test]
    fn unknown_method_and_bad_json_are_errors() {
        let mut s = Server::new();
        let r = call(&mut s, 1, "does/not/exist", json!({}));
        assert_eq!(r["error"]["code"], -32601);
        let r: Value = serde_json::from_str(&s.handle_line("{not json").unwrap()).unwrap();
        assert_eq!(r["error"]["code"], -32700);
    }

    #[test]
    fn tool_errors_are_reported_in_result() {
        let mut s = Server::new();
        let r = call(
            &mut s,
            1,
            "tools/call",
            json!({"name": "find_processes", "arguments": {}}),
        );
        assert_eq!(r["result"]["isError"], true);
        let r = call(
            &mut s,
            2,
            "tools/call",
            json!({"name": "nope", "arguments": {}}),
        );
        assert_eq!(r["error"]["code"], -32602);
    }

    #[test]
    fn live_tools_return_data_for_own_process() {
        let mut s = Server::new();
        let me = std::process::id();
        let r = call(
            &mut s,
            1,
            "tools/call",
            json!({"name": "process_detail", "arguments": {"pid": me}}),
        );
        assert_eq!(r["result"]["isError"], false, "{r}");
        assert_eq!(r["result"]["structuredContent"]["process"]["pid"], me);
        assert!(
            r["result"]["structuredContent"]["process"]
                .get("command")
                .is_none()
        );

        let r = call(
            &mut s,
            2,
            "tools/call",
            json!({"name": "system_overview", "arguments": {}}),
        );
        assert!(
            r["result"]["structuredContent"]["system"]["memory_total_bytes"]
                .as_u64()
                .unwrap()
                > 0
        );

        let r = call(
            &mut s,
            3,
            "tools/call",
            json!({"name": "process_tree", "arguments": {"pid": me, "depth": 1}}),
        );
        assert_eq!(r["result"]["structuredContent"]["pid"], me);
    }
}
