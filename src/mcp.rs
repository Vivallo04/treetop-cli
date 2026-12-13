//! Model Context Protocol server over stdio (`treetop mcp`).
//!
//! Newline-delimited JSON-RPC 2.0. All tools in this version are
//! read-only. Command lines are omitted unless a tool call asks for them,
//! because they can contain tokens or other secrets.

use std::io::{BufRead, Write};
use std::time::{Duration, Instant};

use color_eyre::Result;
use serde_json::{Value, json};

use crate::export::{ExportOptions, ExportSort, JsonSnapshot};
use crate::system::collector::Collector;
use crate::system::grouping::{self, GroupBy};
use crate::system::snapshot::SystemSnapshot;

const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "treetop reports live process and memory data. Start with \
system_overview, then drill down with top_processes, list_groups, find_processes, \
process_detail and process_tree. Memory is resident set size in bytes. \
`subtree_memory_bytes` includes descendants. Groups of kind `agent` are a coding agent \
plus everything it spawned. Command lines are omitted unless include_command is true. \
All tools are read-only.";

pub fn run_stdio() -> Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let mut server = Server::new();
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
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Server {
    pub fn new() -> Self {
        Self {
            collector: None,
            last_refresh: None,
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
            Some(s) => Some(GroupBy::parse(s).ok_or("group_by must be app or user")?),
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
        let by = GroupBy::parse(by_arg).ok_or("by must be app or user")?;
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
        Some(s) => ExportSort::parse(s).ok_or_else(|| "sort must be memory, cpu or name".into()),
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
    let sort = json!({"type": "string", "enum": ["memory", "cpu", "name"], "description": "Sort order (default memory)"});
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
                "group_by": {"type": "string", "enum": ["app", "user"]},
                "include_command": include_command,
            }, "additionalProperties": false},
            "annotations": read_only,
        },
        {
            "name": "list_groups",
            "title": "List groups",
            "description": "Rollups: apps with their helper processes and coding agents with everything they spawned (by=app), or per user (by=user).",
            "inputSchema": {"type": "object", "properties": {
                "by": {"type": "string", "enum": ["app", "user"], "description": "Default app"},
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
    fn tools_are_listed_and_all_read_only() {
        let mut s = Server::new();
        let r = call(&mut s, 1, "tools/list", json!({}));
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 6);
        for t in tools {
            assert_eq!(t["annotations"]["readOnlyHint"], true, "{}", t["name"]);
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
