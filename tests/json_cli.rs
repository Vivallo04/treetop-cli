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
