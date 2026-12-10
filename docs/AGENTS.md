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

All tools are annotated `readOnlyHint: true`. Errors such as an unknown PID
come back as tool results with `isError: true`, so the agent can read and
recover from them.

### Example prompts

- "What is using the most memory right now?"
- "Is anything I started still running a dev server?"
- "How much memory are you (the agent) and your MCP servers using?"
- "Which app has the most processes?"

## JSON CLI

```bash
treetop --json --top 10 --no-cmd                 # biggest processes
treetop --json --group-by app --top 8 --no-cmd   # apps and agent groups
treetop --json --sort cpu --top 5                # busiest processes
treetop --json --watch --interval-ms 5000        # NDJSON stream
treetop schema                                   # JSON Schema of the output
```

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
