//! End-to-end tests for the machine-readable CLI (`--json`, `--watch`).
//! They run the real binary, so they also cover each CI platform's
//! process collection.

use std::process::Command;

fn treetop(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_treetop"))
        .args(args)
        .output()
        .expect("failed to run treetop binary")
}

#[test]
fn json_snapshot_is_valid_and_versioned() {
    let out = treetop(&["--json", "--top", "3", "--sample-ms", "0"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(doc["schema_version"], 1);
    assert!(doc["system"]["memory_total_bytes"].as_u64().unwrap() > 0);
    let procs = doc["processes"].as_array().unwrap();
    assert!(!procs.is_empty() && procs.len() <= 3);
    // Sorted by memory, largest first.
    let mems: Vec<u64> = procs
        .iter()
        .map(|p| p["memory_bytes"].as_u64().unwrap())
        .collect();
    assert!(mems.windows(2).all(|w| w[0] >= w[1]));
}

#[test]
fn json_filter_finds_the_test_process_itself() {
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_stem().unwrap().to_string_lossy().to_string();
    // Process names can be truncated (15 chars on Linux); match a prefix.
    let needle: String = name.chars().take(8).collect();
    let out = treetop(&["--json", "--filter", &needle, "--sample-ms", "0"]);
    assert!(out.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(doc["matched_process_count"].as_u64().unwrap() >= 1);
}

#[test]
fn no_cmd_omits_command_lines() {
    let out = treetop(&["--json", "--no-cmd", "--top", "5", "--sample-ms", "0"]);
    assert!(out.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for p in doc["processes"].as_array().unwrap() {
        assert!(p.get("command").is_none());
    }
}

#[test]
fn watch_emits_one_json_document_per_line() {
    let out = treetop(&[
        "--json",
        "--watch",
        "--count",
        "2",
        "--interval-ms",
        "0",
        "--sample-ms",
        "0",
        "--top",
        "1",
    ]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    for line in lines {
        let doc: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
        assert_eq!(doc["schema_version"], 1);
    }
}

#[test]
fn json_only_flags_are_rejected_without_json() {
    for args in [&["--top", "3"][..], &["--watch"][..], &["--no-cmd"][..]] {
        let out = treetop(args);
        assert!(!out.status.success(), "{args:?} should be rejected");
        assert_eq!(out.status.code(), Some(2));
    }
}

#[test]
fn invalid_sort_is_a_usage_error() {
    let out = treetop(&["--json", "--sort", "bogus"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("possible values"));
}

#[test]
fn schema_subcommand_prints_json_schema() {
    let out = treetop(&["schema"]);
    assert!(out.status.success());
    let schema: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema["title"], "treetop snapshot");
    assert!(schema["$id"].as_str().unwrap().contains("/v1/"));
    for def in ["JsonProcess", "JsonSystem", "JsonGroup"] {
        assert!(schema["$defs"].get(def).is_some(), "missing $defs.{def}");
    }
    let required = schema["required"].as_array().unwrap();
    assert!(required.iter().any(|r| r == "processes"));
}

#[test]
fn group_by_app_emits_groups_that_cover_listed_processes() {
    let out = treetop(&[
        "--json",
        "--group-by",
        "app",
        "--no-cmd",
        "--sample-ms",
        "0",
    ]);
    assert!(out.status.success());
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["group_by"], "app");
    let groups = doc["groups"].as_array().unwrap();
    assert!(!groups.is_empty());
    let grouped: usize = groups
        .iter()
        .map(|g| g["process_count"].as_u64().unwrap() as usize)
        .sum();
    assert_eq!(
        grouped,
        doc["matched_process_count"].as_u64().unwrap() as usize
    );
    for p in doc["processes"].as_array().unwrap() {
        assert!(p["group"].is_string());
        assert!(p["app"].is_string());
    }
}

#[test]
fn mcp_server_handles_a_full_session_over_stdio() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    let mut child = Command::new(env!("CARGO_BIN_EXE_treetop"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn treetop mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |msg: serde_json::Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).expect("response is JSON")
    };

    send(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "clientInfo": {"name": "test", "version": "0"}}}),
    );
    let init = recv();
    assert_eq!(init["result"]["serverInfo"]["name"], "treetop");

    send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    send(serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    let tools = recv();
    assert_eq!(tools["id"], 2, "notification must not produce a response");
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 11);

    send(
        serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "system_overview", "arguments": {}}}),
    );
    let overview = recv();
    assert_eq!(overview["result"]["isError"], false);
    assert!(
        overview["result"]["structuredContent"]["system"]["process_count"]
            .as_u64()
            .unwrap()
            > 0
    );

    send(
        serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "process_detail", "arguments": {"pid": child.id()}}}),
    );
    let detail = recv();
    assert_eq!(detail["result"]["isError"], false, "{detail}");
    assert_eq!(
        detail["result"]["structuredContent"]["process"]["pid"],
        child.id()
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "server should exit cleanly on EOF");
}

#[test]
fn json_output_tolerates_a_reader_that_stops_early() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    // The pretty snapshot is larger than a pipe buffer; close after one line
    // as `| head -1` would.
    let mut child = Command::new(env!("CARGO_BIN_EXE_treetop"))
        .args(["--json", "--sample-ms", "0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert_eq!(first.trim(), "{");
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
