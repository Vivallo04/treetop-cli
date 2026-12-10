//! Process classification and rollups shared by the TUI, `--json` and MCP.
//!
//! - **App**: helper processes are merged into the app that owns them
//!   (Chromium/Electron `--type=` helpers, Firefox content processes,
//!   macOS "… Helper (Renderer)" bundles, `.exe` suffixes).
//! - **Agent**: a coding-agent process (Claude Code, Codex, Gemini CLI, …)
//!   and everything it spawned (MCP servers, language servers, dev servers)
//!   form one group per agent instance.
//! - **Role**: what a process is doing for an agent or developer.

use std::collections::HashMap;

use serde::Serialize;

use super::process::{ProcessInfo, ProcessTree};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupBy {
    App,
    User,
    /// Container (Linux); processes outside containers group as `host`.
    Container,
}

impl GroupBy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "app" => Some(Self::App),
            "user" => Some(Self::User),
            "container" => Some(Self::Container),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupKind {
    App,
    Agent,
    User,
    Container,
    /// Everything not in a container (under `--group-by container`).
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProcessRole {
    /// A coding agent itself (Claude Code, Codex, …).
    Agent,
    /// A Model Context Protocol server.
    McpServer,
    /// A language server (rust-analyzer, tsserver, pyright, …).
    LanguageServer,
    /// A local development server (vite, next dev, webpack, …).
    DevServer,
    /// A local LLM runtime (ollama, llama.cpp server, vLLM, LM Studio, …).
    LlmRuntime,
}

/// Executable basenames of local LLM runtimes (prefix match).
const LLM_RUNTIME_BINARIES: &[&str] = &[
    "ollama",
    "llama-server",
    "llama-cli",
    "llama-cpp",
    "llamafile",
    "koboldcpp",
    "local-ai",
    "localai",
    "lms",
    "lm studio",
    "lm-studio",
    "text-generation-launcher",
];

/// Module or script markers for Python-hosted runtimes, matched in the
/// executable and its first arguments only.
const LLM_RUNTIME_MARKERS: &[&str] = &[
    "vllm",
    "mlx_lm",
    "text-generation-webui",
    "llama_cpp.server",
];

/// Known coding agents: (id, display label, matcher on lowercase name/command).
struct AgentSpec {
    id: &'static str,
    label: &'static str,
    names: &'static [&'static str],
    command_markers: &'static [&'static str],
}

const AGENTS: &[AgentSpec] = &[
    AgentSpec {
        id: "claude-code",
        label: "Claude Code",
        names: &["claude"],
        command_markers: &["@anthropic-ai/claude-code", "/claude-code/"],
    },
    AgentSpec {
        id: "codex",
        label: "Codex CLI",
        names: &["codex"],
        command_markers: &["@openai/codex"],
    },
    AgentSpec {
        id: "gemini-cli",
        label: "Gemini CLI",
        names: &["gemini"],
        command_markers: &["@google/gemini-cli"],
    },
    AgentSpec {
        id: "cursor-agent",
        label: "Cursor Agent",
        names: &["cursor-agent"],
        command_markers: &[],
    },
    AgentSpec {
        id: "copilot-cli",
        label: "GitHub Copilot CLI",
        names: &["copilot"],
        command_markers: &["@github/copilot"],
    },
    AgentSpec {
        id: "aider",
        label: "Aider",
        names: &["aider"],
        command_markers: &["/bin/aider", "-m aider"],
    },
    AgentSpec {
        id: "goose",
        label: "Goose",
        names: &["goose"],
        command_markers: &[],
    },
    AgentSpec {
        id: "opencode",
        label: "opencode",
        names: &["opencode"],
        command_markers: &["opencode-ai"],
    },
];

/// Firefox-style child process names that belong to their parent app.
const CONTENT_HELPER_NAMES: &[&str] = &[
    "web content",
    "isolated web co",
    "isolated web content",
    "webextensions",
    "rdd process",
    "socket process",
    "privileged cont",
    "privileged content",
    "utility process",
    "gpu process",
    "forkserver",
    "file content",
];

const LANGUAGE_SERVER_MARKERS: &[&str] = &[
    "language-server",
    "languageserver",
    "rust-analyzer",
    "gopls",
    "pyright",
    "pylsp",
    "tsserver",
    "clangd",
    "jdtls",
    "lua-language-server",
    "sourcekit-lsp",
    "-lsp",
];

const DEV_SERVER_MARKERS: &[&str] = &[
    "vite",
    "next dev",
    "next-server",
    "webpack serve",
    "webpack-dev-server",
    "nuxt dev",
    "astro dev",
    "remix dev",
    "npm run dev",
    "pnpm dev",
    "yarn dev",
    "bun run dev",
    "rails server",
    "manage.py runserver",
    "uvicorn",
    "flask run",
];

/// Per-process classification.
#[derive(Clone, Debug, Default)]
pub struct ProcessClass {
    pub app: String,
    pub app_key: String,
    /// Agent id (e.g. "claude-code") if this process is an agent.
    pub agent_id: Option<&'static str>,
    /// PID of the nearest agent ancestor (or self), if any.
    pub agent_root: Option<u32>,
    pub role: Option<ProcessRole>,
}

/// Classify every process in the tree.
pub fn classify(tree: &ProcessTree) -> HashMap<u32, ProcessClass> {
    let mut out: HashMap<u32, ProcessClass> = HashMap::with_capacity(tree.processes.len());

    // Agents first (needed for agent_root of descendants).
    let agent_ids: HashMap<u32, &'static str> = tree
        .processes
        .values()
        .filter_map(|p| detect_agent(p).map(|id| (p.pid, id)))
        .collect();

    for p in tree.processes.values() {
        let agent_root = nearest(tree, p.pid, |pid| agent_ids.contains_key(&pid));
        let (app, app_key) = app_name(tree, p);
        let agent_id = agent_ids.get(&p.pid).copied();
        let role = if agent_id.is_some() {
            Some(ProcessRole::Agent)
        } else {
            detect_role(p)
        };
        out.insert(
            p.pid,
            ProcessClass {
                app,
                app_key,
                agent_id,
                agent_root,
                role,
            },
        );
    }
    out
}

pub fn agent_label(id: &str) -> &'static str {
    AGENTS
        .iter()
        .find(|a| a.id == id)
        .map(|a| a.label)
        .unwrap_or("Agent")
}

/// Group key, kind and display label for a process under `by`.
pub fn group_of(
    p: &ProcessInfo,
    class: &ProcessClass,
    classes: &HashMap<u32, ProcessClass>,
    by: GroupBy,
) -> (String, GroupKind, String) {
    match by {
        GroupBy::User => {
            let uid = p.user_id.clone().unwrap_or_else(|| "unknown".into());
            (
                format!("user:{uid}"),
                GroupKind::User,
                format!("user {uid}"),
            )
        }
        GroupBy::Container => match &p.extras.container {
            Some(c) => (
                format!("container:{}", c.id),
                GroupKind::Container,
                format!("{} ({})", c.label(), c.runtime),
            ),
            None => ("host".into(), GroupKind::Host, "host".into()),
        },
        GroupBy::App => {
            if let Some(root) = class.agent_root {
                let id = classes
                    .get(&root)
                    .and_then(|c| c.agent_id)
                    .unwrap_or("agent");
                (
                    format!("agent:{root}"),
                    GroupKind::Agent,
                    format!("{} [{root}]", agent_label(id)),
                )
            } else {
                (
                    format!("app:{}", class.app_key),
                    GroupKind::App,
                    class.app.clone(),
                )
            }
        }
    }
}

fn detect_agent(p: &ProcessInfo) -> Option<&'static str> {
    let name_lower = p.name.to_lowercase();
    let name = strip_exe(&name_lower);
    // Shells run arbitrary scripts that may merely mention an agent path.
    if SHELLS.contains(&name) {
        return None;
    }
    let cmd = p.command.to_lowercase();
    let mut argv = cmd.split_whitespace();
    let argv0 = argv.next().unwrap_or("");
    let argv1 = argv.next().unwrap_or("");
    let argv0_base = strip_exe(argv0.rsplit(['/', '\\']).next().unwrap_or(argv0));
    // Markers only count in the executable or the script it runs
    // (`node …/@anthropic-ai/claude-code/cli.js`), not anywhere in argv.
    let head = format!("{argv0} {argv1}");
    AGENTS
        .iter()
        .find(|a| {
            a.names.iter().any(|n| name == *n || argv0_base == *n)
                || a.command_markers.iter().any(|m| head.contains(m))
        })
        .map(|a| a.id)
}

const SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "fish",
    "ksh",
    "tcsh",
    "csh",
    "nu",
    "cmd",
    "powershell",
    "pwsh",
];

fn detect_role(p: &ProcessInfo) -> Option<ProcessRole> {
    let name_lower = p.name.to_lowercase();
    if SHELLS.contains(&strip_exe(&name_lower)) {
        return None;
    }
    // Only the executable and its first arguments describe what a process
    // *is*; later arguments (file names, scripts, logs) are just data.
    let cmd = p.command.to_lowercase();
    let head: Vec<&str> = cmd.split_whitespace().take(3).collect();
    let head_str = format!("{name_lower} {}", head.join(" "));
    let basenames: Vec<&str> = std::iter::once(name_lower.as_str())
        .chain(head.iter().copied())
        .map(|t| t.rsplit(['/', '\\']).next().unwrap_or(t))
        .collect();

    let is_mcp = head_str.contains("@modelcontextprotocol/")
        || basenames.iter().any(|b| {
            *b == "mcp"
                || b.starts_with("mcp-server")
                || b.ends_with("-mcp")
                || b.ends_with("-mcp-server")
                || b.contains("mcp-server-")
                || b.starts_with("server-mcp")
        });
    if is_mcp {
        return Some(ProcessRole::McpServer);
    }
    // Runtime binaries count only as the process itself (name or argv0),
    // never as an argument (`grep -r llama-server .`).
    let is_llm = basenames.iter().take(2).any(|b| {
        let b = strip_exe(b);
        LLM_RUNTIME_BINARIES
            .iter()
            .any(|m| b == *m || b.starts_with(&format!("{m}_")) || b.starts_with(&format!("{m}-")))
    }) || head.iter().any(|t| {
        LLM_RUNTIME_MARKERS.iter().any(|m| {
            let base = t.rsplit(['/', '\\']).next().unwrap_or(t);
            base == *m || base.starts_with(&format!("{m}.")) || t.contains(&format!("/{m}/"))
        })
    });
    if is_llm {
        return Some(ProcessRole::LlmRuntime);
    }
    if LANGUAGE_SERVER_MARKERS.iter().any(|m| head_str.contains(m)) {
        return Some(ProcessRole::LanguageServer);
    }
    if DEV_SERVER_MARKERS.iter().any(|m| head_str.contains(m)) {
        return Some(ProcessRole::DevServer);
    }
    None
}

/// Nearest ancestor-or-self matching `pred`, walking parent links with a
/// step limit so malformed (cyclic) parent chains cannot loop forever.
fn nearest(tree: &ProcessTree, start: u32, pred: impl Fn(u32) -> bool) -> Option<u32> {
    let mut pid = start;
    for _ in 0..256 {
        if pred(pid) {
            return Some(pid);
        }
        let parent = tree.processes.get(&pid)?.ppid;
        if parent == pid || !tree.processes.contains_key(&parent) {
            return None;
        }
        pid = parent;
    }
    None
}

/// App display name and lowercase key for a process.
fn app_name(tree: &ProcessTree, p: &ProcessInfo) -> (String, String) {
    // Helpers inherit their parent's app, up a bounded chain.
    let mut cur = p;
    for _ in 0..16 {
        if !is_helper(cur) {
            break;
        }
        match tree.processes.get(&cur.ppid) {
            // Never climb into a root (init, launchd, System): a helper
            // orphaned there keeps its own name.
            Some(parent) if parent.pid != cur.pid && parent.ppid != 0 => cur = parent,
            _ => break,
        }
    }
    let display = base_app_name(&cur.name);
    let key = display.to_lowercase();
    (display, key)
}

fn is_helper(p: &ProcessInfo) -> bool {
    let name = p.name.to_lowercase();
    let cmd = p.command.to_lowercase();
    // "… Helper (Renderer)" names already carry the app name, so they are
    // resolved by base_app_name rather than by climbing.
    cmd.contains(" --type=") || CONTENT_HELPER_NAMES.iter().any(|h| name == *h)
}

/// "Google Chrome Helper (Renderer)" -> "Google Chrome", "Code.exe" -> "Code".
pub fn base_app_name(name: &str) -> String {
    let mut s = name.trim().to_string();
    if let Some(idx) = s.find(" (") {
        s.truncate(idx);
    }
    let lower = s.to_lowercase();
    if let Some(idx) = lower.find(" helper") {
        s.truncate(idx);
    }
    let s = strip_exe(&s).trim().to_string();
    if s.is_empty() { name.to_string() } else { s }
}

fn strip_exe(s: &str) -> &str {
    s.strip_suffix(".exe")
        .or_else(|| s.strip_suffix(".EXE"))
        .unwrap_or(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::process::{ProcessState, build_process_tree_from_flat};

    fn p(pid: u32, ppid: u32, name: &str, cmd: &str, mem: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            command: cmd.into(),
            memory_bytes: mem,
            cpu_percent: 0.0,
            user_id: Some("1000".into()),
            group_id: None,
            status: ProcessState::Running,
            children: vec![],
            group_name: None,
            priority: None,
            io_stats: None,
            extras: Default::default(),
        }
    }

    fn tree() -> ProcessTree {
        build_process_tree_from_flat(vec![
            p(1, 0, "init", "/sbin/init", 1),
            p(10, 1, "chrome", "/opt/google/chrome/chrome", 100),
            p(
                11,
                10,
                "chrome",
                "/opt/google/chrome/chrome --type=renderer",
                50,
            ),
            p(
                12,
                10,
                "chrome",
                "/opt/google/chrome/chrome --type=gpu-process",
                30,
            ),
            p(20, 1, "firefox", "/usr/lib/firefox/firefox", 80),
            p(
                21,
                20,
                "Isolated Web Co",
                "/usr/lib/firefox/firefox -contentproc",
                40,
            ),
            p(30, 1, "Google Chrome Helper (Renderer)", "", 5),
            p(40, 1, "claude", "claude", 200),
            p(
                41,
                40,
                "node",
                "node /x/@modelcontextprotocol/server-filesystem /tmp",
                20,
            ),
            p(42, 40, "rust-analyzer", "rust-analyzer", 60),
            p(43, 42, "rust-analyzer-proc-macro-srv", "", 5),
            p(50, 1, "node", "node node_modules/.bin/vite", 70),
            p(60, 1, "Code.exe", "C:\\Code.exe", 10),
        ])
    }

    #[test]
    fn helpers_roll_up_into_their_app() {
        let t = tree();
        let c = classify(&t);
        assert_eq!(c[&11].app, "chrome");
        assert_eq!(c[&12].app, "chrome");
        assert_eq!(c[&21].app, "firefox");
        assert_eq!(c[&30].app, "Google Chrome");
        assert_eq!(c[&60].app, "Code");
    }

    #[test]
    fn agent_tree_is_detected_with_roles() {
        let t = tree();
        let c = classify(&t);
        assert_eq!(c[&40].agent_id, Some("claude-code"));
        assert_eq!(c[&40].role, Some(ProcessRole::Agent));
        assert_eq!(c[&41].agent_root, Some(40));
        assert_eq!(c[&41].role, Some(ProcessRole::McpServer));
        assert_eq!(c[&42].role, Some(ProcessRole::LanguageServer));
        assert_eq!(c[&43].agent_root, Some(40));
        assert_eq!(c[&50].role, Some(ProcessRole::DevServer));
        assert_eq!(c[&50].agent_root, None);
        assert_eq!(c[&10].agent_root, None);
    }

    #[test]
    fn app_grouping_puts_agent_children_under_agent() {
        let t = tree();
        let c = classify(&t);
        let (key, kind, label) = group_of(&t.processes[&43], &c[&43], &c, GroupBy::App);
        assert_eq!(key, "agent:40");
        assert_eq!(kind, GroupKind::Agent);
        assert_eq!(label, "Claude Code [40]");
        let (key, kind, _) = group_of(&t.processes[&12], &c[&12], &c, GroupBy::App);
        assert_eq!(key, "app:chrome");
        assert_eq!(kind, GroupKind::App);
    }

    #[test]
    fn user_grouping() {
        let t = tree();
        let c = classify(&t);
        let (key, kind, _) = group_of(&t.processes[&10], &c[&10], &c, GroupBy::User);
        assert_eq!(key, "user:1000");
        assert_eq!(kind, GroupKind::User);
    }

    #[test]
    fn nearest_terminates_on_parent_cycle() {
        let t = build_process_tree_from_flat(vec![p(5, 6, "a", "", 1), p(6, 5, "b", "", 1)]);
        assert_eq!(nearest(&t, 5, |_| false), None);
        let c = classify(&t);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn shell_mentioning_agent_path_is_not_an_agent() {
        let sh = p(
            356,
            1,
            "sh",
            "/bin/sh -c if true; then exec /opt/x/@anthropic-ai/claude-code/cli.js; fi",
            1,
        );
        assert_eq!(detect_agent(&sh), None);
        let node = p(
            7,
            1,
            "node",
            "node /usr/lib/node_modules/@anthropic-ai/claude-code/cli.js",
            1,
        );
        assert_eq!(detect_agent(&node), Some("claude-code"));
        let late = p(
            8,
            1,
            "python3",
            "python3 tool.py --log /x/@openai/codex/",
            1,
        );
        assert_eq!(detect_agent(&late), None);
    }

    #[test]
    fn mcp_role_needs_a_real_server_marker() {
        let yes = [
            ("treetop", "treetop mcp"),
            (
                "node",
                "node /x/@modelcontextprotocol/server-filesystem /tmp",
            ),
            ("github-mcp-server", "github-mcp-server stdio"),
            ("node", "npx -y figma-mcp"),
        ];
        for (name, cmd) in yes {
            assert_eq!(
                detect_role(&p(1, 0, name, cmd, 1)),
                Some(ProcessRole::McpServer),
                "{cmd}"
            );
        }
        let no = [
            ("python3", "python3 /tmp/tools/mcp_client.py ./treetop mcp"),
            ("bash", "/bin/bash -c treetop mcp"),
            ("vim", "vim notes-about-mcp.md"),
        ];
        for (name, cmd) in no {
            assert_eq!(detect_role(&p(1, 0, name, cmd, 1)), None, "{cmd}");
        }
    }

    #[test]
    fn llm_runtimes_are_recognised() {
        let yes = [
            ("ollama", "/usr/local/bin/ollama serve"),
            (
                "ollama_llama_se",
                "/usr/lib/ollama/runners/ollama_llama_server --model x",
            ),
            ("llama-server", "llama-server -m model.gguf --port 8080"),
            (
                "python3",
                "python3 -m vllm.entrypoints.openai.api_server --model m",
            ),
            ("vllm", "vllm serve meta-llama/Llama-3-8B"),
            ("python", "python -m mlx_lm.server --model m"),
            ("python", "python /home/u/text-generation-webui/server.py"),
            (
                "LM Studio",
                "/Applications/LM Studio.app/Contents/MacOS/LM Studio",
            ),
            ("ollama.exe", "C:\\Program Files\\Ollama\\ollama.exe serve"),
        ];
        for (name, cmd) in yes {
            assert_eq!(
                detect_role(&p(1, 0, name, cmd, 1)),
                Some(ProcessRole::LlmRuntime),
                "{cmd}"
            );
        }
        let no = [
            ("vim", "vim vllm-notes.md"),
            ("bash", "bash -c ollama serve"),
            ("python3", "python3 benchmark.py --compare ollama"),
            ("grep", "grep -r llama-server ."),
        ];
        for (name, cmd) in no {
            assert_ne!(
                detect_role(&p(1, 0, name, cmd, 1)),
                Some(ProcessRole::LlmRuntime),
                "{cmd}"
            );
        }
    }

    #[test]
    fn container_grouping_separates_host() {
        use crate::system::containers::ContainerInfo;
        let mut a = p(10, 1, "nginx", "nginx", 5);
        a.extras.container = Some(ContainerInfo {
            runtime: "docker",
            id: "4f1c2a3b4c5d6e7f".into(),
            name: Some("web".into()),
        });
        let h = p(11, 1, "bash", "bash", 1);
        let tree =
            build_process_tree_from_flat(vec![p(1, 0, "init", "init", 1), a.clone(), h.clone()]);
        let classes = classify(&tree);
        let ga = group_of(&a, &classes[&10], &classes, GroupBy::Container);
        assert_eq!(
            ga,
            (
                "container:4f1c2a3b4c5d6e7f".into(),
                GroupKind::Container,
                "web (docker)".into()
            )
        );
        let gh = group_of(&h, &classes[&11], &classes, GroupBy::Container);
        assert_eq!(gh.1, GroupKind::Host);
    }

    #[test]
    fn plain_words_are_not_mistaken_for_roles() {
        assert_eq!(detect_role(&p(1, 0, "bash", "bash -l", 1)), None);
        assert_eq!(
            detect_role(&p(1, 0, "postgres", "postgres -D /data", 1)),
            None
        );
    }
}
