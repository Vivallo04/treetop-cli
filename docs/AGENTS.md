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
| `top_processes` | Biggest processes by memory, CPU or name; optional `group_by` (`app`, `user`). |
| `list_groups` | Rollups: apps with their helpers, coding agents with everything they spawned, or users. |
| `find_processes` | Case-insensitive search on name and command line. |
| `process_detail` | One process: stats, app, role, owning agent, ancestors and children. |
| `process_tree` | Nested descendants with subtree memory, largest first. |
| `diagnose` | Findings with severity, PIDs and a suggested next step: memory/swap pressure, runaway CPU, memory growth, zombies, duplicate dev servers, heavy agent trees. |
| `plan_action` | Dry run of terminating (`term`) or force-killing (`kill`) a process, optionally with its descendants. Returns targets, protected processes skipped, memory freed, whether policy allows it, and a token. Changes nothing. |
| `execute_action` | Executes a plan. Needs the token and the same `pid`, `signal` and `include_children`. Annotated `destructiveHint: true`. |
| `recent_actions` | Audit log of plans and executions (agents and TUI), pending plans, and the current policy. |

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

### Example prompts

- "What is using the most memory right now?"
- "Is anything I started still running a dev server?"
- "How much memory are you (the agent) and your MCP servers using?"
- "Which app has the most processes?"
- "Run a diagnose and tell me what needs attention."
- "That dev server on 5173 is a duplicate; plan stopping it and ask me first."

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
