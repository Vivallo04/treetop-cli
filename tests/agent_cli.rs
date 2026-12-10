//! End-to-end tests for the agent subcommands (`kill`, `diagnose`, `wait`,
//! `actions`) against the real binary. Each test gets its own config and
//! audit log in a temp directory.

use std::path::PathBuf;
use std::process::{Child, Command, Output};
use std::time::{Duration, Instant};

struct Env {
    dir: PathBuf,
    config: PathBuf,
}

impl Env {
    fn new(name: &str, agent_toml: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("treetop-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let audit = dir.join("audit.jsonl");
        let config = dir.join("config.toml");
        // Literal string: Windows paths contain backslashes.
        std::fs::write(
            &config,
            format!("[agent]\naudit_log = '{}'\n{agent_toml}\n", audit.display()),
        )
        .unwrap();
        Self { dir, config }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_treetop"))
            .arg("--config")
            .arg(&self.config)
            .args(args)
            .output()
            .expect("run treetop")
    }

    fn json(&self, args: &[&str]) -> (i32, serde_json::Value) {
        let out = self.run(args);
        let code = out.status.code().unwrap_or(-1);
        let v = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{args:?} -> not JSON ({e}): {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (code, v)
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A harmless long-running process on every platform: treetop waiting for
/// a process that never appears.
fn victim() -> Child {
    let child = Command::new(env!("CARGO_BIN_EXE_treetop"))
        .args([
            "wait",
            "--until",
            "running:no-such-process-zz",
            "--timeout-ms",
            "60000",
        ])
        .spawn()
        .expect("spawn victim");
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
fn kill_is_a_dry_run_and_disabled_by_default() {
    let env = Env::new("default", "");
    let mut v = victim();
    let pid = v.id().to_string();
    let (code, plan) = env.json(&["kill", &pid, "--json"]);
    assert_eq!(code, 0);
    assert_eq!(plan["allowed"], false);
    assert!(
        plan["policy_error"]
            .as_str()
            .unwrap()
            .contains("allow_actions")
    );
    assert_eq!(plan["targets"][0]["pid"].as_u64().unwrap(), v.id() as u64);
    assert!(v.try_wait().unwrap().is_none(), "a dry run must not kill");

    // Executing is refused too, even with the token it printed.
    let token = plan["token"].as_str().unwrap();
    let (code, err) = env.json(&["kill", &pid, "--confirm", token, "--json"]);
    assert_eq!(code, 1);
    assert_eq!(err["error"]["kind"], "policy");
    assert!(v.try_wait().unwrap().is_none());
    v.kill().unwrap();
    let _ = v.wait();
}

#[test]
fn plan_then_confirm_terminates_and_is_audited() {
    let env = Env::new("allow", "allow_actions = true");
    let mut v = victim();
    let pid = v.id().to_string();

    let (_, plan) = env.json(&["kill", &pid, "--json"]);
    assert_eq!(plan["allowed"], true, "{plan}");
    let token = plan["token"].as_str().unwrap().to_string();

    // A wrong token, or the right token with a different signal, is refused.
    let (code, err) = env.json(&[
        "kill",
        &pid,
        "--confirm",
        "tt-9999999999-0000000000000000",
        "--json",
    ]);
    assert_eq!((code, err["error"]["kind"].as_str()), (1, Some("token")));
    let (code, err) = env.json(&[
        "kill",
        &pid,
        "--signal",
        "kill",
        "--confirm",
        &token,
        "--json",
    ]);
    assert_eq!(code, 1, "{err}");
    assert!(v.try_wait().unwrap().is_none());

    let (code, result) = env.json(&["kill", &pid, "--confirm", &token, "--json"]);
    assert_eq!(code, 0, "{result}");
    assert_eq!(result["succeeded"], 1);
    assert!(
        exited_within(&mut v, Duration::from_secs(5)),
        "victim should exit"
    );

    let (_, log) = env.json(&["actions", "--json"]);
    let events: Vec<&str> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert!(
        events.contains(&"planned") && events.contains(&"executed"),
        "{events:?}"
    );
}

#[test]
fn rate_limit_and_protection_hold() {
    let env = Env::new("limits", "allow_actions = true\nmax_actions_per_minute = 0");
    let mut v = victim();
    let pid = v.id().to_string();
    let (_, plan) = env.json(&["kill", &pid, "--json"]);
    let token = plan["token"].as_str().unwrap();
    let (code, err) = env.json(&["kill", &pid, "--confirm", token, "--json"]);
    assert_eq!(
        (code, err["error"]["kind"].as_str()),
        (1, Some("rate_limited"))
    );
    v.kill().unwrap();
    let _ = v.wait();

    // The test runner is an ancestor of the treetop process: protected.
    let me = std::process::id().to_string();
    let (code, err) = env.json(&["kill", &me, "--json"]);
    assert_eq!(code, 1);
    assert_eq!(err["error"]["kind"], "protected", "{err}");
}

#[test]
fn diagnose_reports_status_and_can_gate() {
    let env = Env::new("diag", "");
    let (code, report) = env.json(&["diagnose", "--json", "--duration-ms", "300"]);
    assert_eq!(code, 0);
    assert_eq!(report["schema_version"], 1);
    assert!(["ok", "info", "warning", "critical"].contains(&report["status"].as_str().unwrap()));
    assert!(report["findings"].is_array());
    assert_eq!(report["samples"], 3);
    let out = env.run(&["diagnose", "--duration-ms", "300"]);
    assert_eq!(out.status.code(), Some(0), "no --fail-on: always 0");
    assert!(String::from_utf8_lossy(&out.stdout).contains("status:"));
    let out = env.run(&["diagnose", "--duration-ms", "300", "--fail-on", "nope"]);
    assert_eq!(out.status.code(), Some(2), "bad level is a usage error");
}

#[test]
fn wait_meets_times_out_and_rejects_bad_conditions() {
    let env = Env::new("wait", "");
    let (code, v) = env.json(&["wait", "--until", "mem<=100%", "--json"]);
    assert_eq!(code, 0);
    assert_eq!(v["met"], true);

    let start = Instant::now();
    let (code, v) = env.json(&[
        "wait",
        "--until",
        "running:no-such-process-zz",
        "--timeout-ms",
        "800",
        "--interval-ms",
        "200",
        "--json",
    ]);
    assert_eq!(code, 124);
    assert_eq!(v["timed_out"], true);
    assert!(start.elapsed() < Duration::from_secs(10));

    let out = env.run(&["wait", "--until", "disk<5%"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown metric"));
}

#[test]
fn wait_sees_a_process_exit() {
    let env = Env::new("gone", "");
    let mut v = victim();
    let pid = v.id();
    let waiter = std::thread::spawn({
        let config = env.config.clone();
        move || {
            Command::new(env!("CARGO_BIN_EXE_treetop"))
                .arg("--config")
                .arg(config)
                .args([
                    "wait",
                    "--until",
                    &format!("gone:{pid}"),
                    "--timeout-ms",
                    "15000",
                    "--interval-ms",
                    "200",
                ])
                .output()
                .unwrap()
        }
    });
    std::thread::sleep(Duration::from_millis(600));
    v.kill().unwrap();
    let _ = v.wait();
    let out = waiter.join().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("has exited"));
}
