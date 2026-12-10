//! End-to-end tests for v0.6: approving agent actions in the TUI (the test
//! writes the TUI's decision through the library), MCP `await_approval`,
//! `treetop agents`, and per-process CPU time and peak memory. They run
//! against the real binary on every CI platform.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use treetop::actions::{AuditEntry, AuditLog};

fn treetop() -> Command {
    Command::new(env!("CARGO_BIN_EXE_treetop"))
}

fn json_of(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "not JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

struct Env {
    dir: PathBuf,
    config: PathBuf,
    audit: PathBuf,
}

impl Env {
    fn new(name: &str, agent_toml: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("treetop-v06-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        let audit = dir.join("audit.jsonl");
        std::fs::write(
            &config,
            format!(
                "[agent]\naudit_log = '{}'\nallow_actions = true\n{agent_toml}\n",
                audit.display()
            ),
        )
        .unwrap();
        Self { dir, config, audit }
    }

    fn json(&self, args: &[&str]) -> (i32, serde_json::Value) {
        let out = treetop()
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .output()
            .unwrap();
        (out.status.code().unwrap_or(-1), json_of(&out))
    }

    fn log(&self) -> AuditLog {
        AuditLog {
            path: self.audit.clone(),
        }
    }

    /// Stand in for the human in the TUI: decide the request `id`.
    fn decide(&self, id: &str, approved: bool) {
        let log = self.log();
        let request = log
            .tail(2000)
            .into_iter()
            .find(|e| e.event == "awaiting_approval" && e.approval_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("no awaiting_approval entry for {id}"));
        log.append(&AuditEntry::decided(&request, approved));
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn victim() -> Child {
    let child = treetop()
        .args([
            "wait",
            "--until",
            "running:no-such-process-zz",
            "--timeout-ms",
            "60000",
        ])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    child
}

fn exited_within(child: &mut Child, limit: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < limit {
        if child.try_wait().unwrap().is_some() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn tui_approval_gates_cli_execution_across_processes() {
    let env = Env::new("approve", "approval = 'tui'");
    let mut v = victim();
    let pid = v.id().to_string();

    let (_, plan) = env.json(&["kill", &pid, "--json"]);
    assert_eq!(plan["allowed"], true, "{plan}");
    let token = plan["token"].as_str().unwrap().to_string();

    // Without a decision the agent is told to wait (exit 3) and nothing
    // happens to the process.
    let (code, waiting) = env.json(&["kill", &pid, "--confirm", &token, "--json"]);
    assert_eq!(code, 3, "{waiting}");
    assert_eq!(waiting["status"], "awaiting_approval");
    let id = waiting["approval_id"].as_str().unwrap().to_string();
    assert!(
        v.try_wait().unwrap().is_none(),
        "must not act before approval"
    );

    // `wait --until approved:ID` times out while undecided.
    let (code, _) = env.json(&[
        "wait",
        "--until",
        &format!("approved:{id}"),
        "--timeout-ms",
        "300",
        "--json",
    ]);
    assert_eq!(code, 124);

    env.decide(&id, true);
    let (code, w) = env.json(&[
        "wait",
        "--until",
        &format!("approved:{id}"),
        "--timeout-ms",
        "5000",
        "--json",
    ]);
    assert_eq!(code, 0, "{w}");

    let (code, result) = env.json(&["kill", &pid, "--confirm", &token, "--json"]);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["succeeded"], 1, "{result}");
    assert!(exited_within(&mut v, Duration::from_secs(5)));

    let events: Vec<String> = env.log().tail(100).into_iter().map(|e| e.event).collect();
    for want in ["planned", "awaiting_approval", "approved", "executed"] {
        assert!(events.iter().any(|e| e == want), "{want} in {events:?}");
    }
}

#[test]
fn a_denied_request_stays_denied() {
    let env = Env::new("deny", "approval = 'tui'");
    let mut v = victim();
    let pid = v.id().to_string();
    let (_, plan) = env.json(&["kill", &pid, "--json"]);
    let token = plan["token"].as_str().unwrap().to_string();
    let (code, waiting) = env.json(&["kill", &pid, "--confirm", &token, "--json"]);
    assert_eq!(code, 3);
    let id = waiting["approval_id"].as_str().unwrap().to_string();

    env.decide(&id, false);
    let (code, w) = env.json(&[
        "wait",
        "--until",
        &format!("approved:{id}"),
        "--timeout-ms",
        "5000",
        "--json",
    ]);
    assert_eq!(code, 1, "a denial ends the wait: {w}");
    let (code, err) = env.json(&["kill", &pid, "--confirm", &token, "--json"]);
    assert_eq!((code, err["error"]["kind"].as_str()), (1, Some("denied")));
    assert!(v.try_wait().unwrap().is_none(), "denied: process lives");
    v.kill().unwrap();
    let _ = v.wait();
}

#[test]
fn mcp_await_approval_returns_once_the_human_decides() {
    let env = Env::new("mcp", "approval = 'tui'");
    let mut v = victim();
    let pid = v.id();

    let mut child = treetop()
        .arg("--config")
        .arg(&env.config)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut next_id = 0;
    let mut call = |name: &str, args: serde_json::Value| -> serde_json::Value {
        next_id += 1;
        let msg = serde_json::json!({"jsonrpc": "2.0", "id": next_id, "method": "tools/call",
            "params": {"name": name, "arguments": args}});
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let r: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(r["result"]["isError"], false, "{name}: {r}");
        r["result"]["structuredContent"].clone()
    };

    let plan = call("plan_action", serde_json::json!({"pid": pid}));
    let token = plan["token"].as_str().unwrap().to_string();
    let args = serde_json::json!({"pid": pid, "token": token});
    let waiting = call("execute_action", args.clone());
    assert_eq!(waiting["status"], "awaiting_approval", "{waiting}");
    let id = waiting["approval_id"].as_str().unwrap().to_string();

    let pending = call(
        "await_approval",
        serde_json::json!({"approval_id": id, "timeout_ms": 200}),
    );
    assert_eq!(pending["status"], "pending", "{pending}");

    // The human approves while the agent is waiting.
    let started = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(400));
            env.decide(&id, true);
        });
        let decided = call(
            "await_approval",
            serde_json::json!({"approval_id": id, "timeout_ms": 20000}),
        );
        assert_eq!(decided["status"], "approved", "{decided}");
    });
    assert!(started.elapsed() < Duration::from_secs(10));

    let done = call("execute_action", args);
    assert_eq!(done["succeeded"], 1, "{done}");
    assert!(exited_within(&mut v, Duration::from_secs(5)));
    drop(stdin);
    let _ = child.wait();
}

#[test]
fn token_mode_never_waits_for_approval() {
    let env = Env::new("token", "");
    let mut v = victim();
    let pid = v.id().to_string();
    let (_, plan) = env.json(&["kill", &pid, "--json"]);
    let token = plan["token"].as_str().unwrap().to_string();
    let (code, result) = env.json(&["kill", &pid, "--confirm", &token, "--json"]);
    assert_eq!(code, 0, "{result}");
    assert!(exited_within(&mut v, Duration::from_secs(5)));
}

#[test]
fn processes_carry_cpu_time_and_peak_memory() {
    let out = treetop()
        .args(["--json", "--filter", "v06_cli", "--top", "50"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let v = json_of(&out);
    let procs = v["processes"].as_array().unwrap();
    let me = procs
        .iter()
        .find(|p| p["pid"] == std::process::id())
        .unwrap_or_else(|| panic!("test process missing: {v}"));
    assert!(me["cpu_time_ms"].as_u64().is_some(), "{me}");
    // Peak memory is readable for our own process on every CI platform.
    let peak = me["peak_memory_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("{me}"));
    assert!(peak > 0, "{me}");
}

#[test]
fn agents_json_lists_agent_trees() {
    let out = treetop().args(["agents", "--json"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let v = json_of(&out);
    let agents = v["agents"].as_array().unwrap();
    // CI may or may not run inside a coding agent; check the shape of any
    // row we get.
    for a in agents {
        for field in [
            "agent",
            "agent_id",
            "root_pid",
            "process_count",
            "memory_bytes",
            "peak_memory_bytes",
            "cpu_time_ms",
            "cpu_percent",
            "listening_ports",
            "busiest_pid",
            "roles",
        ] {
            assert!(a.get(field).is_some(), "missing {field}: {a}");
        }
        assert!(a["process_count"].as_u64().unwrap() >= 1);
    }
    // Text output works with and without agents.
    let out = treetop().arg("agents").output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn waiting_on_an_unknown_approval_fails_fast() {
    let env = Env::new("unknown", "approval = 'tui'");
    let started = Instant::now();
    // --timeout-ms 0 means "no timeout": this must still return.
    let (code, v) = env.json(&[
        "wait",
        "--until",
        "approved:0123456789abcdef",
        "--timeout-ms",
        "0",
        "--json",
    ]);
    assert_eq!(code, 1, "{v}");
    assert!(v.get("unknown").is_some(), "{v}");
    assert!(started.elapsed() < Duration::from_secs(10));
}
