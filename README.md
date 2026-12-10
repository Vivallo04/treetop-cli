# TreeTop CLI

![treetop](assets/v0.2-screenshot.png)


`treetop` is a cross-platform terminal UI process monitor that visualizes memory usage as an interactive treemap.

## Features

- Linux/macOS/Windows support
- Treemap-based process visualization
- Sort modes: memory, cpu, name
- Size tiles by memory, CPU, disk I/O or GPU memory (`m`)
- App, coding-agent and container views (`g`)
- Listening ports per process (`treetop ports`, "what is on :3000?")
- Approve or deny coding-agent actions from the TUI with one key (`approval = "tui"`)
- Per-agent accounting: memory now and at peak, CPU time and ports for each coding agent's process tree (`treetop agents`)
- GPU memory per process (NVIDIA on Linux/Windows, AMD/Intel on Linux) and local LLM runtimes (ollama, llama.cpp, vLLM, LM Studio…)
- Filtering, zoom in/out, and process detail panel
- Multiple color modes (name, memory, cpu, user, group, mono)
- Theme cycling (dark, vivid, light, colorblind)
- Config file support (`~/.config/treetop/config.toml`)
- Customizable keybinds with in-app help overlay (`?`)
- Optional perf tracing instrumentation and headless perf capture

## Install

### From source

```bash
cargo install --path .
```

### Build release binary

```bash
cargo build --release
```

## Usage

```bash
treetop
```

Show help:

```bash
treetop --help
```

Common options:

```bash
# refresh every second
treetop --refresh-rate 1000

# load custom config file
treetop --config ./config.toml

# force color support mode
treetop --color truecolor

# use categorical process-name coloring
treetop --color-mode name
```

Perf capture mode (headless, requires `perf-tracing` feature):

```bash
cargo run --features perf-tracing -- --perf-capture

# tune capture run
cargo run --features perf-tracing -- \
	--perf-capture \
	--perf-iterations 300 \
	--perf-width 200 \
	--perf-height 60 \
	--perf-output target/perf/perf_spans.jsonl
```

## JSON output (scripts and AI agents)

`treetop --json` takes one snapshot, prints it as JSON and exits. No terminal UI, so it works in pipes, scripts, CI and coding agents.

```bash
treetop --json --top 10                 # 10 biggest processes by memory
treetop --json --sort cpu --top 5       # busiest processes
treetop --json --filter node --no-cmd   # only matching processes, without command lines
treetop --json | jq '.processes[0]'     # biggest process
treetop --json --watch --interval-ms 5000 --top 5   # NDJSON stream, one snapshot per line
treetop --json --sort io --top 5        # heaviest disk writers/readers right now
treetop --json --group-by container     # one group per container, plus `host` (Linux)
treetop ports                           # every listening socket with its process
treetop ports --port 5173 --json        # who is on :5173? exit 1 if nobody
```

| Flag | Meaning |
|---|---|
| `--top N` | Keep the first N processes after sorting |
| `--sort memory\|cpu\|name\|io\|gpu` | Sort order (default `memory`); `io` is the current disk read+write rate |
| `--filter TEXT` | Case-insensitive match on name or command line |
| `--no-cmd` | Omit command lines (they can contain tokens or other secrets) |
| `--sample-ms MS` | CPU sampling window (default 500 ms); CPU usage needs two samples |
| `--watch` | Keep sampling; print one compact snapshot per line (NDJSON) |
| `--interval-ms MS` | With `--watch`: time between snapshots (default 2000 ms) |
| `--count N` | With `--watch`: stop after N snapshots |
| `--group-by app\|user\|container` | Also emit rolled-up `groups`: apps with their helpers and coding agents with everything they spawned, users, or containers |

The document has a `schema_version` (currently `1`); it changes only on breaking changes, and new fields may be added within a version. Top-level keys: `schema_version`, `treetop_version`, `timestamp_unix_ms`, `system` (memory, swap, CPU, load average, process count), `matched_process_count`, `truncated` and `processes`. Each process has `pid`, `ppid`, `name`, `command`, `memory_bytes`, `subtree_memory_bytes` (process plus descendants, what the treemap sizes by), `cpu_percent`, `state`, `user_id`, `group_name`, `priority`, `io_read_bytes`, `io_write_bytes` and `children`. Values the platform cannot provide are `null`. Each process also has `app`, `role` (`agent`, `mcp_server`, `language_server`, `dev_server`, `llm_runtime` or `null`) and `agent_root_pid`.

Since v0.5 each process also has:

| Field | Linux | macOS | Windows |
|---|---|---|---|
| `listening_ports` (`[{port, protocol, address}]`) | yes | yes | yes |
| `container` (`{runtime, id, name}`) | yes (docker, podman, kubernetes, lxc, nspawn) | `null`: containers run in a VM | `null`: containers run in a VM |
| `gpu_memory_bytes` | NVIDIA (NVML), AMD/Intel (DRM fdinfo) | `null`: no per-process VRAM API; unified memory is in `memory_bytes` | NVIDIA (NVML) |
| `io_rate_bytes_per_sec` | yes | yes | yes |

Container names come from the Docker or Podman socket when it is reachable; otherwise the 12-character id is shown.

`treetop schema` prints the JSON Schema for this document.

### MCP server

`treetop mcp` runs a [Model Context Protocol](https://modelcontextprotocol.io) server over stdio. Inspection tools are read-only (`system_overview`, `top_processes`, `list_groups`, `find_processes`, `process_detail`, `process_tree`, `find_port`, `agent_usage`, `diagnose`, `recent_actions`, `await_approval`); `plan_action` and `execute_action` stop or renice processes only through a dry run and confirmation token, and only if you enable agent actions (see below). For example, in Claude Code:

```bash
claude mcp add treetop -- treetop mcp
```

Setup for Codex, Cursor, Gemini CLI and Claude Desktop, and how grouping works, is in [docs/AGENTS.md](docs/AGENTS.md).

### Diagnose, wait and safe actions

```bash
treetop diagnose                          # findings with severity and a next step
treetop diagnose --fail-on warning        # exit 1 if anything is warning or worse
treetop wait --until 'mem<70%' --timeout-ms 120000   # exit 0 when met, 124 on timeout
treetop wait --until gone:4242            # until a process exits
treetop kill 4242 --tree                  # dry run: targets, memory freed, a token
treetop kill 4242 --tree --confirm tt-…   # execute (needs allow_actions = true)
treetop renice 4242 --nice 10             # dry run: lower a build's priority instead of killing it
treetop actions                           # audit log of plans and executions
treetop agents                            # each coding agent's processes, memory, peak, CPU time
```

`diagnose` also reports coding agents keeping 1.5+ cores busy (suggesting a renice), duplicate dev servers with their ports, containers using a lot of memory (with the `docker stop` to use instead of killing processes), and local LLM runtimes holding a model in memory while idle.

`treetop kill` never acts without a dry run first, never touches system processes or the process tree of whoever called it, and never escalates `term` to `kill`. Agent actions are off until you turn them on:

```toml
[agent]
allow_actions = true            # default false: dry runs only
allowed_signals = ["term"]      # add "kill" to allow force-kill, "renice" to allow renice
allow_priority_raise = false    # renice may only lower priority unless true
max_actions_per_minute = 5
require_confirmation = true     # executing needs the dry-run token
token_ttl_secs = 120
protected = ["postgres", "Docker Desktop"]   # never touched
# audit_log = "/path/to/audit.jsonl"          # default: user state dir
approval = "token"              # "tui": every agent execution waits for you in the TUI
approval_ttl_secs = 600         # how long a request can wait for you (tui mode)
```

#### Approving agent actions in the TUI

With `approval = "tui"`, an agent that executes a plan gets `awaiting_approval` back (exit code 3 on the CLI) instead of acting. The TUI status bar shows `⚠ 1 approval`; press `a` to see the request (who asked, what, how much memory, which container, when it expires), then `y` to approve or `n` to deny. The agent waits with `treetop wait --until approved:<id>` or the MCP tool `await_approval`, then executes. Execution re-checks everything (start times, policy, protected processes) just as in token mode.

There is deliberately no command-line approve: an agent with a shell could approve itself. Like the token, approval guards against mistakes, not against a hostile program running as you.

## Controls

Default keybinds:

- `q`: quit
- `/`: filter mode
- `k` / `K`: kill / force kill selected process
- `n`: lower the selected process's priority (nice +5, up to 19)
- `c`: cycle color mode
- `t`: cycle theme
- `g`: cycle view: processes, apps (helpers merged into apps, coding agents with their child processes), containers (when any are running)
- `m`: cycle what tile size means: memory, CPU, disk I/O, GPU memory (when reported)
- `a`: agent activity & health: agent requests awaiting your approval (`y` / `n`, `↑↓` to select), findings, coding agents, plans awaiting confirmation, recent actions
- `d`: toggle detail panel
- `s`: cycle sort mode (memory/cpu/name)
- `Enter` / `Esc`: zoom in / zoom out
- `r`: refresh data
- `?`: toggle help overlay
- `↑↓←→`: navigate
- `Ctrl+C`: always quit

## Configuration

`treetop` loads config from `~/.config/treetop/config.toml` by default (or from `--config <PATH>`).

```toml
[general]
refresh_rate_ms = 2000
default_color_mode = "name"      # name | memory | cpu | user | group | mono
show_detail_panel = false
sparkline_length = 60
color_support = "auto"           # auto | truecolor | 256 | mono
default_sort = "memory"          # memory | cpu | name
size_metric = "memory"           # memory | cpu | io | gpu

[treemap]
min_rect_width = 6
min_rect_height = 2
group_threshold = 0.01
max_visible_procs = 25
border_style = "thin"            # thin | thick | none
animation_frames = 5

[colors]
theme = "vivid"                  # dark | vivid | light | colorblind
heat_low = "#475569"
heat_mid = "#f97316"
heat_high = "#ec4899"

[keybinds]
quit = "q"
filter = "/"
kill = "k"
force_kill = "K"
renice = "n"
cycle_color = "c"
cycle_theme = "t"
toggle_detail = "d"
zoom_in = "Enter"
zoom_out = "Esc"
help = "?"
cycle_sort = "s"
refresh = "r"
toggle_group = "g"
toggle_activity = "a"
cycle_metric = "m"
```

## Development

```bash
cargo fmt -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
```

Additional docs:

- Release notes: `docs/RELEASE_NOTES_v0.2.md`
- Changelog: `docs/CHANGELOG.md`

## License

MIT. See `LICENSE`.
