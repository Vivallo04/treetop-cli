//! End-to-end tests for v0.5: listening ports (`treetop ports`, MCP
//! `find_port`), the io/gpu sorts, container grouping and `treetop renice`.
//! They run against the real binary on every CI platform.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::Duration;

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

#[test]
fn ports_reports_the_process_listening_on_a_port() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let out = treetop()
        .args(["ports", "--port", &port.to_string(), "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let v = json_of(&out);
    assert_eq!(v["port"], port);
    let rows = v["listening"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["pid"] == std::process::id() && r["protocol"] == "tcp"),
        "test process not reported on :{port}: {v}"
    );
    drop(listener);
}

#[test]
fn ports_exits_1_when_nothing_listens() {
    // Bind and release, so the port is (almost certainly) free.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let out = treetop()
        .args(["ports", "--port", &port.to_string(), "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json_of(&out)["listening"].as_array().unwrap().len(), 0);
}

#[test]
fn mcp_find_port_names_the_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let mut child = treetop()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |msg: serde_json::Value| -> serde_json::Value {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    call(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}}),
    );
    let r = call(
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "find_port", "arguments": {"port": port}}}),
    );
    assert_eq!(r["result"]["isError"], false, "{r}");
    let rows = r["result"]["structuredContent"]["listening"]
        .as_array()
        .unwrap_or_else(|| panic!("{r}"));
    assert!(
        rows.iter().any(|row| row["pid"] == std::process::id()),
        "{r}"
    );
    drop(stdin);
    let _ = child.wait();
    drop(listener);
}

#[test]
fn io_and_gpu_sorts_and_container_grouping_are_accepted() {
    for args in [
        &["--json", "--sort", "io", "--top", "3"][..],
        &["--json", "--sort", "gpu", "--top", "3"][..],
        &["--json", "--group-by", "container", "--top", "1"][..],
    ] {
        let out = treetop().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        let v = json_of(&out);
        let p = &v["processes"][0];
        for field in [
            "listening_ports",
            "container",
            "gpu_memory_bytes",
            "io_rate_bytes_per_sec",
        ] {
            assert!(p.get(field).is_some(), "{args:?}: missing {field} in {p}");
        }
        if args.contains(&"container") {
            // On a host without containers this is the single `host` group.
            let groups = v["groups"].as_array().unwrap();
            assert!(groups.iter().any(|g| g["kind"] == "host"), "{v}");
        }
    }
}

struct Env {
    dir: PathBuf,
    config: PathBuf,
}

impl Env {
    fn new(name: &str, agent_toml: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("treetop-v05-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        let audit = dir.join("audit.jsonl");
        std::fs::write(
            &config,
            format!("[agent]\naudit_log = '{}'\n{agent_toml}\n", audit.display()),
        )
        .unwrap();
        Self { dir, config }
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

#[test]
fn renice_is_refused_until_allowed_then_goes_through_plan_and_token() {
    let mut v = victim();
    let pid = v.id().to_string();

    // allow_actions alone is not enough: "renice" must be listed.
    let env = Env::new("renice-denied", "allow_actions = true");
    let (code, plan) = env.json(&["renice", &pid, "--nice", "5", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(plan["allowed"], false);
    assert!(
        plan["policy_error"].as_str().unwrap().contains("renice"),
        "{plan}"
    );
    // CI runners may start processes at a non-zero niceness (macOS runners
    // use -10), so work relative to what the dry run reports.
    let base = plan["targets"][0]["nice"].as_i64().unwrap_or(0);
    assert!(base <= 12, "test needs headroom above nice {base}");
    let (lower, other) = ((base + 5).to_string(), (base + 7).to_string());
    let raise = (base - 5).max(-20).to_string();

    let env = Env::new(
        "renice",
        "allow_actions = true\nallowed_signals = ['term', 'renice']",
    );
    // Raising priority is refused by default.
    let (_, raised) = env.json(&["renice", &pid, "--nice", &raise, "--json"]);
    assert!(
        base == -20
            || raised["policy_error"]
                .as_str()
                .unwrap_or_default()
                .contains("allow_priority_raise"),
        "{raised}"
    );

    let (_, plan) = env.json(&["renice", &pid, "--nice", &lower, "--json"]);
    assert_eq!(plan["allowed"], true, "{plan}");
    assert_eq!(plan["action"]["renice"], base + 5);
    assert_eq!(plan["memory_freed_bytes"], 0);
    let token = plan["token"].as_str().unwrap().to_string();

    // The token is bound to the niceness.
    let (code, err) = env.json(&[
        "renice",
        &pid,
        "--nice",
        &other,
        "--confirm",
        &token,
        "--json",
    ]);
    assert_eq!((code, err["error"]["kind"].as_str()), (1, Some("token")));

    let (code, result) = env.json(&[
        "renice",
        &pid,
        "--nice",
        &lower,
        "--confirm",
        &token,
        "--json",
    ]);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["succeeded"], 1, "{result}");

    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let nice: i32 = stat[stat.rfind(')').unwrap() + 1..]
            .split_whitespace()
            .nth(16)
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(i64::from(nice), base + 5);
    }
    assert!(
        v.try_wait().unwrap().is_none(),
        "renice must not stop the process"
    );

    let (_, log) = env.json(&["actions", "--json"]);
    let text = log.to_string();
    assert!(text.contains("renice"), "audit log: {text}");

    v.kill().unwrap();
    let _ = v.wait();
}
