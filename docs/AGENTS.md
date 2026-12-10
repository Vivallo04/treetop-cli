# Using treetop with AI agents

treetop gives coding agents an accurate, structured view of what is using a
machine, without scraping a terminal UI. There are two ways in:

| | Best for | Command |
|---|---|---|
| **MCP server** | Agents that support the Model Context Protocol (Claude Code, Codex, Cursor, Gemini CLI, Claude Desktop) | `treetop mcp` |
| **JSON CLI** | Any agent or script that can run a shell command | `treetop --json` |

Everything in this version is **read-only**: no tool can kill, renice or
otherwise change a process. Command lines are left out by default because they
can contain tokens or passwords; ask for them explicitly (`include_command` in
MCP, or drop `--no-cmd` on the CLI).

## MCP setup

`treetop mcp` speaks MCP over stdio. Point your agent at it:

**Claude Code**

```bash
claude mcp add treetop -- treetop mcp
# or for all your projects:
claude mcp add --scope user treetop -- treetop mcp
```

**Codex CLI** (`~/.codex/config.toml`)

```toml
[mcp_servers.treetop]
command = "treetop"
args = ["mcp"]
```

**Cursor** (`~/.cursor/mcp.json`), **Gemini CLI** (`~/.gemini/settings.json`)
and **Claude Desktop** (`claude_desktop_config.json`) use the same shape:

```json
{
  "mcpServers": {
    "treetop": { "command": "treetop", "args": ["mcp"] }
  }
}
```

If `treetop` is not on the agent's `PATH`, use the absolute path to the binary.

### Tools

| Tool | What it returns |
|---|---|
| `system_overview` | Memory, swap, CPU, load and the biggest apps / agent groups. Start here. |
| `top_processes` | Biggest processes by memory, CPU, name, disk I/O rate (`io`) or GPU memory (`gpu`); optional `group_by` (`app`, `user`, `container`). |
| `list_groups` | Rollups: apps with their helpers, coding agents with everything they spawned, users, or containers (Linux). |
| `find_processes` | Case-insensitive search on name and command line. |
| `process_detail` | One process: stats, app, role, owning agent, ancestors and children. |
| `process_tree` | Nested descendants with subtree memory, largest first. |
| `find_port` | Which process listens on a port ("what is on :3000?"), or every listening socket. Returns pid, name, app, role, owning agent and container. |
| `agent_usage` | Each running coding agent and everything it spawned: processes, memory now and at peak, lifetime CPU time, CPU %, ports, busiest descendant, and a breakdown by role. Optional `agent_root_pid`. |
| `diagnose` | Findings with severity, PIDs and a suggested next step: memory/swap pressure, runaway CPU, memory growth, zombies, duplicate dev servers (with ports), heavy agent trees, agent trees keeping 1.5+ cores busy (`agent_cpu_hog`), heavy containers, idle local LLM runtimes. |
| `plan_action` | Dry run of terminating (`action: term`), force-killing (`kill`) or renicing (`renice` with `nice`) a process, optionally with its descendants. Returns targets (with their container), protected processes skipped, memory freed, notes, whether policy allows it, and a token. Changes nothing. |
| `execute_action` | Executes a plan. Needs the token and the same `pid`, `action` (and `nice`) and `include_children`. Annotated `destructiveHint: true`. |
| `recent_actions` | Audit log of plans and executions (agents and TUI), pending plans, and the current policy. |
| `await_approval` | When `execute_action` returned `awaiting_approval`, waits (up to `timeout_ms`, max 60 s) for the user to approve or deny in the TUI. Returns `approved`, `denied`, `expired` or `pending`. |

Everything except `execute_action` is annotated `readOnlyHint: true`.
Errors such as an unknown PID or a refused action come back as tool results
with `isError: true`, so the agent can read and recover from them.

## Letting agents stop processes

Off by default. An agent can always *plan* (dry run), but executing needs
the user's opt-in in `~/.config/treetop/config.toml`:

```toml
[agent]
allow_actions = true          # default false
allowed_signals = ["term"]    # default; add "kill" to allow force-kill
max_actions_per_minute = 5    # counted from the audit log, across processes
require_confirmation = true   # execute needs the plan's token
token_ttl_secs = 120
protected = ["postgres"]      # extra names never touched
```

The flow is always plan, show the user, execute:

1. `plan_action {pid, signal, include_children}` lists what would be
   signalled (children before parents), what is skipped as protected, and
   the memory freed, and returns a token such as `tt-1796862589-f4b99fe0…`.
2. The agent shows the plan to the user.
3. `execute_action` with the same arguments and the token. It is refused if
   the token expired, if any target exited or was replaced by a new process
   with the same PID, if the arguments differ, or if the rate limit is hit.

Never touched, whatever the config: PIDs ≤ 4 and other root processes,
init/systemd/launchd/sshd and Windows system processes, treetop itself, and
every ancestor of the treetop process (the agent and the terminal session
that launched it). `term` is never escalated to `kill`.

Every plan and execution goes to `audit.jsonl` in the user state directory
(`~/.local/state/treetop` on Linux), as do kills made in the TUI. See it with
`treetop actions`, the `recent_actions` tool, or the `a` overlay in the TUI.

The token is a guard against mistakes and stale plans, not a security
boundary: anything that can run `treetop` as the user can also send signals
directly.

### When the user approves in the TUI

With `approval = "tui"` in `[agent]`, `execute_action` does not act on its
own. It returns (as a normal result, not an error):

```json
{"status": "awaiting_approval", "approval_id": "f4b99fe0…", "next_step": "…"}
```

The request appears in the user's treetop TUI (`a` overlay, `y` / `n`). The
agent should:

1. Tell the user it is waiting for their approval in treetop.
2. Call `await_approval {approval_id}` (repeat while it returns `pending`),
   or on the CLI run `treetop wait --until approved:<id>` (exit 0 approved,
   1 denied, unknown or expired, 124 timed out).
3. Once approved, call `execute_action` again with the same arguments and
   token. If denied, do not retry; ask the user what they want instead.

The CLI reports the same state with exit code 3 and, with `--json`,
`{"status": "awaiting_approval", "approval_id": …}`. Requests expire with
the token (`approval_ttl_secs`, default 600). There is no way to approve
from the command line, by design.

### Example prompts

- "What is using the most memory right now?"
- "Is anything I started still running a dev server?"
- "How much memory are you (the agent) and your MCP servers using?"
- "Which app has the most processes?"
- "Run a diagnose and tell me what needs attention."
- "That dev server on 5173 is a duplicate; plan stopping it and ask me first."
- "How much CPU time have you and your subprocesses used today?"

## JSON CLI

```bash
treetop --json --top 10 --no-cmd                 # biggest processes
treetop --json --group-by app --top 8 --no-cmd   # apps and agent groups
treetop --json --sort cpu --top 5                # busiest processes
treetop --json --watch --interval-ms 5000        # NDJSON stream
treetop schema                                   # JSON Schema of the output
treetop diagnose --json                          # findings
treetop wait --until 'mem<70%' --json            # block until met (exit 124 on timeout)
treetop kill PID --tree --json                   # dry-run plan with token
treetop actions --json                           # audit log
```

Exit codes for the agent subcommands: `0` success, `1` refused or failed
(or `diagnose --fail-on` threshold reached), `2` usage error, `124` wait
timed out.

The document carries `schema_version` (currently `1`). It only changes on a
breaking change; new optional fields can appear within a version. Use
`treetop schema` to validate output or generate types.

## How grouping works

- **Apps**: helper processes are merged into the app that owns them:
  Chromium/Electron `--type=` helpers, Firefox content processes,
  macOS "… Helper (Renderer)" bundles, and `.exe` suffixes on Windows.
- **Agents**: a recognised coding agent (Claude Code, Codex CLI, Gemini CLI,
  Cursor Agent, GitHub Copilot CLI, Aider, Goose, opencode) and every process
  it spawned form one group per agent instance, e.g. `Claude Code [4242] ×5`.
- **Roles**: each process may carry a `role`: `agent`, `mcp_server`,
  `language_server` or `dev_server`. Roles are decided from the executable
  and its first arguments only, so a script that merely mentions "mcp" is not
  labelled a server.

The same app view is available in the TUI: press `g`. Kill and zoom are
disabled there, because a tile stands for many processes.

## Modern workloads (v0.5)

- **Ports.** Prefer `find_port` (or `treetop ports --port N --json`) to `lsof`/`netstat`: it works the same on Linux, macOS and Windows and tells you which app or agent owns the listener.
- **Containers.** On Linux each process carries `container: {runtime, id, name}`. When a plan's targets run in a container, its `notes` say so: stop the container with its runtime instead of killing processes inside it. On macOS and Windows containers run inside a VM and `container` is `null`.
- **GPU and local models.** `gpu_memory_bytes` is set where the platform reports it (NVIDIA on Linux/Windows, AMD/Intel on Linux); `null` means unknown, not zero. Processes like `ollama serve` or `llama-server` have `role: "llm_runtime"`; `diagnose` reports one that holds ≥2 GB while idle.
- **Renice before kill.** A runaway build or test run can often be slowed instead of killed: plan `action: renice` with `nice: 10`. The user must list `"renice"` in `allowed_signals`; lowering niceness (raising priority) also needs `allow_priority_raise = true`.

## Humans in the loop (v0.6)

- **Approvals.** See [When the user approves in the TUI](#when-the-user-approves-in-the-tui). Handle `awaiting_approval` as a normal outcome, not a failure.
- **Agent accounting.** `agent_usage` (or `treetop agents --json`) reports each coding agent tree: `process_count`, `memory_bytes`, `peak_memory_bytes` (sum of members' peaks, an upper bound), `cpu_time_ms` (lifetime CPU of processes still running), `cpu_percent`, `listening_ports`, `busiest_pid` and `roles`. Every process in `--json` output also carries `cpu_time_ms` and `peak_memory_bytes` (`null` where unreadable, e.g. other users' processes).
- **CPU hogs.** `diagnose` reports `agent_cpu_hog` when an agent tree keeps 1.5+ cores busy across samples, naming the busiest descendant and suggesting a renice.
