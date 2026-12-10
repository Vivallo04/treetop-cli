# Changelog

All notable changes to **Treetop** will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added (v0.6: humans in the loop)
- `[agent] approval = "tui"`: agent executions wait for the user's decision in the TUI. The status bar shows `⚠ N approvals`; the `a` overlay lists requests (actor, action, targets, memory, notes, expiry) with `y` approve, `n` deny and `↑↓` select. Decisions go to the audit log (`approved` / `denied` events).
- `execute_action` and the CLI return `awaiting_approval` with an `approval_id` (CLI exit code 3); `treetop wait --until approved:ID` (exit 1 on denial) and the MCP tool `await_approval` wait for the decision. `approval_ttl_secs` (default 600) sets how long a request can wait.
- Per-process `cpu_time_ms` (lifetime CPU) and `peak_memory_bytes` (Linux `VmHWM`, macOS lifetime max footprint, Windows peak working set) in `--json` output; group rollups sum them. The detail panel shows CPU time and peak memory.
- `treetop agents [--json]` and the MCP tool `agent_usage`: per coding agent tree, processes by role, memory now and at peak, CPU time, CPU %, ports and the busiest descendant. The activity overlay lists coding agents.
- `diagnose`: `agent_cpu_hog` when an agent tree keeps 1.5+ cores busy, suggesting a renice.
- TUI: `n` lowers the selected process's priority by 5 (`keybinds.renice`), audited like TUI kills.
- macOS: per-process disk I/O (and so the I/O rate, `--sort io` and the I/O size metric) through `proc_pid_rusage`.

### Changed (v0.6)
- `ports`, `actions` and `agents` text output stop quietly when the reader goes away (`| head`).
- Synthetic treemap tiles ("Other", the capped host tile) are flagged explicitly; a real PID 0 process (macOS `kernel_task`) keeps its size line.
- Plans waiting for approval are no longer also listed as awaiting confirmation.

### Added (v0.5: modern workloads)
- Listening ports on Linux, macOS and Windows: `listening_ports` on every process, a Ports line in the detail panel, `treetop ports [--port N] [--json]` (exit 1 if nothing listens on N) and the MCP tool `find_port`.
- Containers on Linux (docker, podman, kubernetes, lxc, systemd-nspawn) from cgroups, named through the Docker/Podman socket when reachable: `container` on every process, `--group-by container` / MCP `list_groups by=container`, and a containers view on `g` in the TUI.
- GPU memory per process: NVIDIA through NVML (loaded at runtime, Linux and Windows) and AMD/Intel through DRM fdinfo on Linux. `gpu_memory_bytes` is `null` where the platform has no per-process figure (macOS).
- `llm_runtime` role for ollama, llama.cpp (llama-server/cli), vLLM, LM Studio, koboldcpp, LocalAI, text-generation-webui and mlx_lm.
- Disk I/O rate per process (`io_rate_bytes_per_sec`), available from the first sample.
- `--sort io|gpu` and MCP `top_processes sort=io|gpu`.
- TUI: `m` cycles what tile size means (memory, CPU, disk I/O, GPU memory); `general.size_metric` sets the default.
- `treetop renice PID --nice N` and MCP `plan_action action=renice nice=N`, through the same dry-run/token/policy/audit pipeline as kill. Needs `"renice"` in `allowed_signals`; raising priority also needs `allow_priority_raise = true`.
- `diagnose`: `heavy_container` and `idle_llm_runtime` findings; duplicate dev servers list their ports.
- Action plans name the container of each target and suggest stopping the container instead.

### Changed (v0.5)
- MCP `plan_action` / `execute_action` take `action` (`term`, `kill`, `renice`); `signal` remains as an alias.

### Added (v0.4: agents can act, safely)
- `treetop kill PID [--tree] [--signal term|kill]`: a dry run by default that lists the targets, protected processes it skips and memory freed, and prints a confirmation token; `--confirm TOKEN` executes. `--json` on every agent subcommand.
- `[agent]` config section. Agent actions are off until `allow_actions = true`; only `term` is allowed by default; rate limit, token lifetime, extra protected names and audit log path are configurable.
- Protected processes: system roots, init/systemd/launchd/sshd and Windows system processes, treetop and its ancestors (the calling agent and its session), and configured names.
- Audit log (`audit.jsonl` in the user state directory) of every plan and execution, including kills from the TUI; `treetop actions` shows it.
- `treetop diagnose [--duration-ms] [--fail-on LEVEL] [--json]`: memory/swap pressure, runaway CPU, memory growth, zombies, duplicate dev servers, heavy agent trees, each with a suggested next step.
- `treetop wait --until COND`: wait for memory/swap/CPU thresholds, a process to exit or appear, or one process's memory/CPU; exit 124 on timeout.
- MCP tools `plan_action`, `execute_action` (annotated destructive), `diagnose` and `recent_actions`.
- TUI: `a` opens the agent activity & health overlay.

### Changed (v0.4)
- SIGTERM failures are reported instead of silently escalating to SIGKILL.
- `--config` can be given before or after a subcommand.

### Added

- **`--json` snapshot mode** - prints one versioned JSON snapshot (`schema_version: 1`) and exits, for scripts and AI agents; supports `--top`, `--sort memory|cpu|name`, `--filter`, `--no-cmd` and `--sample-ms`
- **`--watch` NDJSON stream** - with `--json`, emits one compact snapshot per line every `--interval-ms` (default 2000) until interrupted or `--count` is reached; exits cleanly when the reader closes the pipe
- **`treetop schema`** - prints the JSON Schema (draft 2020-12) of the `--json` document, generated from the same types that produce it
- **App and agent grouping** - `--group-by app|user` adds rolled-up `groups`; helpers merge into their app, and a coding agent (Claude Code, Codex, Gemini CLI, …) groups with everything it spawned. Every process now carries `app`, `role` (`agent`, `mcp_server`, `language_server`, `dev_server`) and `agent_root_pid`
- **`treetop mcp`** - read-only MCP server over stdio with `system_overview`, `top_processes`, `list_groups`, `find_processes`, `process_detail` and `process_tree`; command lines omitted unless requested
- **TUI app view** - `g` toggles a treemap of apps and agent groups (e.g. `chrome ×4`); kill and zoom are disabled there
- **docs/AGENTS.md** - setup for Claude Code, Codex, Cursor, Gemini CLI and Claude Desktop

### Fixed

- Header and key bar on narrow terminals: card titles shorten (`RAM`, `CPU 12%`), the process count compacts, and key hints drop by priority instead of being clipped mid-word
- User and group ids are plain values (`1000`) everywhere, not `Uid(1000)`
- Help overlay widens to fit its longest line

## [0.2.1] - 2026-12-09

### Added

- **Generic platform fallback** - the crate no longer fails to compile on operating systems other than Linux, macOS and Windows (#4); platform-specific extras report as unavailable there. Linux, macOS and Windows remain the supported platforms

### Fixed

- **Linux RSS double-counting** - per-process threads (tasks) are no longer enumerated as separate processes, so totals no longer over-count memory (#3)
- **Windows stack overflow** - a process reported as its own parent (Windows' System Idle Process, PID 0) made the process tree cyclic and subtree sizing recursed forever; self-links are now dropped and subtree sizing is iterative and cycle-safe (also safe for very deep trees)
- **Treemap gaps at fractional sizes** - tile edges are now rounded edge-by-edge instead of origin + size, so adjacent tiles always share a seam; previously some terminal sizes (e.g. 80x24) showed blank 1-cell strips and broken seams between tiles
- **Clipped gauge labels** - RAM/SWAP labels pick the most detailed text that fits (`used/total MB (pct%)` → `used/total MB` → `pct%`) instead of being cut mid-word on narrow terminals

### Changed

- Updated `sysinfo` to 0.39.6
- Release workflow produces consistently named, packaged artifacts per target

## [0.2.0] - 2026-02-22

### Added

- **Sort modes** - `SortMode` enum (Memory / CPU / Name) with `s` key to cycle; default configurable via `[general] default_sort`
- **Full TOML configuration** - `~/.config/treetop/config.toml` with `[general]`, `[treemap]`, `[colors]`, and `[keybinds]` sections
- **Customizable keybinds** - 12 remappable actions via `[keybinds]` config section; arrow keys and Ctrl+C remain hardwired
- **`ResolvedKeybinds` system** - resolves string config values to `KeyCode` at startup via `parse_key()`
- **Help overlay** - `?` key opens a centered modal showing all current keybinds; press `?` or `Esc` to dismiss
- **`ProcessState` enum** - typed process states (Running, Sleeping, Stopped, Zombie, Idle, Unknown) replacing raw `String` status field
- **Platform-specific process introspection**:
  - **Linux**: cgroup names from `/proc/<pid>/cgroup`, priority from `/proc/<pid>/stat`, I/O bytes from `/proc/<pid>/io`
  - **macOS**: app bundle name via `libproc`, priority via `libc::getpriority`, I/O returns `None` gracefully
  - **Windows**: `GetPriorityClass` and `GetProcessIoCounters` via `windows-sys`
- **`BorderStyle::Thick` and `BorderStyle::None`** variants with `has_border()` helper method
- **Help overlay module** (`src/ui/help.rs`) with centered modal rendering
- **Cross-compilation CI** - `cross-check` job for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-gnu`
- **Release targets** - 6 platform builds: x86_64-linux-gnu, x86_64-linux-musl, aarch64-linux-gnu, x86_64-apple-darwin, aarch64-apple-darwin, x86_64-windows-msvc
- **131 tests** across lib, binary, integration, snapshot, and layout test crates

### Changed

- `ProcessInfo.status` type changed from `String` to `ProcessState` enum
- `TreemapItem.id` / `TreemapRect.id` renamed to `.pid` throughout the codebase
- Selection bar now displays PID prefix: `[1234] firefox     512 MB`
- `compute_layout()` uses sort-mode-aware ordering instead of always sorting by memory
- `map_key_normal()` uses configurable `ResolvedKeybinds` comparisons instead of hardcoded match arms
- `Ctrl+C` always quits regardless of `InputMode` (hardwired safety mechanism)
- Arrow keys remain hardwired and are not configurable

### Removed

- **Nested recursive treemap** (`nested-treemap` feature flag) - implemented but removed due to poor visual quality at typical terminal sizes

## [0.1.0] - 2026-02-06

### Added

- **Squarified treemap visualization** - Bruls et al. 2000 algorithm with area conservation and containment guarantees
- **System data collection** via `sysinfo` crate - CPU, memory, swap, load average, per-process stats
- **Single-threaded tokio event loop** with `tokio::select!` multiplexing key, tick, and animate events
- **Process filtering** - `/` key enters filter mode with incremental text search on name and command
- **Process killing** - `k` for SIGTERM, `K` for SIGKILL with status feedback
- **Zoom into process children** - `Enter` to zoom, `Esc` to zoom out, breadcrumb trail
- **Six color modes** - ByName, ByMemory, ByCpu, ByUser, ByGroup, Monochrome
- **Three theme presets** - Vivid (dark), Pastel (dark), Light
- **Sparkline history** - per-process memory/CPU ring buffer with configurable length
- **Animated layout transitions** - 5-frame lerp between old/new layouts (40ms per frame, ~200ms total)
- **Count-cap grouping** - `max_visible_procs` (default 25) caps visible rectangles; remaining grouped as "Other"
- **4-pass seam-based rendering pipeline** - backgrounds, Unicode box-drawing seams, labels, selection heavy border
- **Detail panel** - `d` toggles a side panel with process info, command, and sparkline
- **Mouse selection** - click to select processes in the treemap
- **Process tree hierarchy** - parent-child relationships with subtree memory sizing
- **ANSI-256 and truecolor support** with automatic detection and `color_support` config override
- **Criterion benchmarks** for treemap layout performance
- **`insta` snapshot tests** for UI rendering
- **`proptest` property-based tests** for treemap algorithm invariants
- **Architecture boundary tests** ensuring lib crate does not import from binary crate

[Unreleased]: https://github.com/Vivallo04/treetop-cli/compare/v0.2.1...HEAD
[0.2.1]: https://github.com/Vivallo04/treetop-cli/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/Vivallo04/treetop-cli/compare/523cf1c...v0.2.0
[0.1.0]: https://github.com/Vivallo04/treetop-cli/tree/523cf1c
