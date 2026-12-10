//! Safe process actions for agents: plan → confirm → execute → audit.
//!
//! 1. [`plan`] resolves the targets (optionally the whole subtree), refuses
//!    protected processes, estimates memory freed and issues a short-lived
//!    confirmation token. Planning never changes anything.
//! 2. [`execute`] re-plans, checks the token (same targets, same process
//!    start times, not expired), the policy and the rate limit, then signals
//!    each target. A signal the OS refuses is reported, never escalated.
//! 3. Every plan and execution is appended to a JSON-lines audit log, which
//!    also backs the rate limit across separate CLI invocations.
//!
//! Tokens stop blind or stale execution (a PID reused by another program
//! fails the start-time check). They are a guard against mistakes, not a
//! security boundary against a process that can already read the user's
//! files.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sysinfo::{Signal, System};

use crate::config::AgentConfig;
use crate::system::kill::{
    KillResult, current_niceness, kill_process, process_start_id, set_niceness,
};
use crate::system::process::ProcessTree;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Ask the process to exit (SIGTERM; TerminateProcess on Windows).
    Terminate,
    /// Force the process to stop (SIGKILL).
    Kill,
    /// Change scheduling niceness (-20..=19; higher is lower priority).
    Renice(i8),
}

impl ActionKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "term" | "terminate" | "sigterm" => Some(Self::Terminate),
            "kill" | "sigkill" => Some(Self::Kill),
            _ => None,
        }
    }

    pub fn policy_name(self) -> &'static str {
        match self {
            Self::Terminate => "term",
            Self::Kill => "kill",
            Self::Renice(_) => "renice",
        }
    }

    /// What a plan would do, for humans: "terminate", "renice to 10".
    pub fn describe(self) -> String {
        match self {
            Self::Terminate => "terminate".into(),
            Self::Kill => "force-kill".into(),
            Self::Renice(n) => format!("renice to {n}"),
        }
    }

    fn frees_memory(self) -> bool {
        !matches!(self, Self::Renice(_))
    }
}

/// Who asked for an action (recorded in the audit log).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    Cli,
    Mcp,
    Tui,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Target {
    pub pid: u32,
    pub name: String,
    pub memory_bytes: u64,
    /// Container the process runs in (Linux), by name or short id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// Current niceness, for renice plans, where it can be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nice: Option<i32>,
    #[serde(skip)]
    pub start_time: u64,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct Blocked {
    pub pid: u32,
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct ActionPlan {
    pub action: ActionKind,
    pub root_pid: u32,
    pub include_children: bool,
    /// Processes that would be signalled (children before parents).
    pub targets: Vec<Target>,
    /// Processes in scope that will not be touched, and why.
    pub blocked: Vec<Blocked>,
    /// Resident memory of the targets: an upper bound on what is freed
    /// (0 for renice).
    pub memory_freed_bytes: u64,
    /// Advice for the caller, e.g. a better way to stop a container.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Whether policy currently allows executing this plan.
    pub allowed: bool,
    /// Why execution is not allowed, when `allowed` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_error: Option<String>,
    /// Pass to execute; absent when there is nothing allowed to run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    pub expires_at_unix: u64,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct TargetOutcome {
    pub pid: u32,
    pub name: String,
    pub ok: bool,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, JsonSchema)]
pub struct ActionResult {
    pub action: ActionKind,
    pub root_pid: u32,
    pub outcomes: Vec<TargetOutcome>,
    pub succeeded: usize,
    pub failed: usize,
    pub memory_freed_bytes: u64,
}

#[derive(Debug)]
pub enum ActionError {
    NotFound(u32),
    Policy(String),
    Token(String),
    RateLimited(String),
    Protected(String),
    /// `approval = "tui"`: a human has not decided yet. Carries the
    /// approval id to wait on.
    AwaitingApproval(String),
    /// A human denied this plan in the TUI.
    Denied(String),
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(pid) => write!(f, "no process with pid {pid}"),
            Self::Policy(m) | Self::Token(m) | Self::RateLimited(m) | Self::Protected(m) => {
                f.write_str(m)
            }
            Self::AwaitingApproval(id) => write!(
                f,
                "waiting for approval {id} in the treetop TUI (press `a`, then `y`); \
                 retry with the same token once approved"
            ),
            Self::Denied(id) => write!(f, "approval {id} was denied in the treetop TUI"),
        }
    }
}

/// Names that are never touched, on any platform (lowercase, without .exe).
const ALWAYS_PROTECTED: &[&str] = &[
    "init",
    "systemd",
    "launchd",
    "kernel_task",
    "windowserver",
    "loginwindow",
    "sshd",
    "dbus-daemon",
    "system",
    "system idle process",
    "registry",
    "smss",
    "csrss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "svchost",
    "dwm",
];

/// Everything needed to decide what is protected.
pub struct Guard<'a> {
    pub tree: &'a ProcessTree,
    pub policy: &'a AgentConfig,
    /// The caller's own process (treetop) — it and its ancestors (the agent
    /// and the session that launched it) are protected.
    pub self_pid: u32,
}

impl Guard<'_> {
    fn protected_ancestry(&self) -> HashSet<u32> {
        let mut set = HashSet::new();
        let mut pid = self.self_pid;
        for _ in 0..128 {
            if !set.insert(pid) {
                break;
            }
            match self.tree.processes.get(&pid) {
                Some(p) if p.ppid != pid && self.tree.processes.contains_key(&p.ppid) => {
                    pid = p.ppid
                }
                _ => break,
            }
        }
        set
    }

    /// Why `pid` must not be touched, if it must not.
    pub fn protection_reason(&self, pid: u32, ancestry: &HashSet<u32>) -> Option<String> {
        let p = self.tree.processes.get(&pid)?;
        let lower = p.name.to_lowercase();
        let name = lower.strip_suffix(".exe").unwrap_or(&lower);
        if pid <= 4 || p.ppid == 0 {
            return Some("system root process".into());
        }
        if ancestry.contains(&pid) {
            return Some(if pid == self.self_pid {
                "treetop itself".into()
            } else {
                "ancestor of the caller (the agent or its session)".into()
            });
        }
        if ALWAYS_PROTECTED.contains(&name) {
            return Some(format!("protected system process ({})", p.name));
        }
        if self
            .policy
            .protected
            .iter()
            .any(|n| n.to_lowercase() == name || n.to_lowercase() == lower)
        {
            return Some(format!("protected by config ({})", p.name));
        }
        None
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// "12s ago", "3m ago", "2h ago", "4d ago".
pub fn ago(ts_unix: u64) -> String {
    let s = now_unix().saturating_sub(ts_unix);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

/// Build a plan. Never changes anything.
pub fn plan(
    guard: &Guard,
    sys: &System,
    root_pid: u32,
    action: ActionKind,
    include_children: bool,
    secret: &[u8],
) -> Result<ActionPlan, ActionError> {
    let tree = guard.tree;
    if !tree.processes.contains_key(&root_pid) {
        return Err(ActionError::NotFound(root_pid));
    }
    let ancestry = guard.protected_ancestry();

    // Scope: the root, plus descendants (post-order: children first, so a
    // parent cannot respawn them before they are signalled).
    let mut scope = Vec::new();
    if include_children {
        let mut stack = vec![(root_pid, false)];
        let mut seen = HashSet::new();
        while let Some((pid, expanded)) = stack.pop() {
            if expanded {
                scope.push(pid);
                continue;
            }
            if !seen.insert(pid) {
                continue;
            }
            stack.push((pid, true));
            if let Some(p) = tree.processes.get(&pid) {
                for &c in &p.children {
                    stack.push((c, false));
                }
            }
        }
    } else {
        scope.push(root_pid);
    }

    let mut targets = Vec::new();
    let mut blocked = Vec::new();
    for pid in scope {
        let Some(p) = tree.processes.get(&pid) else {
            continue;
        };
        if let Some(reason) = guard.protection_reason(pid, &ancestry) {
            blocked.push(Blocked {
                pid,
                name: p.name.clone(),
                reason,
            });
            continue;
        }
        let start_time = process_start_id(sys, pid);
        targets.push(Target {
            pid,
            name: p.name.clone(),
            memory_bytes: p.memory_bytes,
            container: p.extras.container.as_ref().map(|c| c.label()),
            nice: matches!(action, ActionKind::Renice(_))
                .then(|| current_niceness(pid))
                .flatten(),
            start_time,
        });
    }

    // A protected root is never acted on, even if children are allowed.
    if blocked.iter().any(|b| b.pid == root_pid) {
        let reason = blocked
            .iter()
            .find(|b| b.pid == root_pid)
            .map(|b| b.reason.clone())
            .unwrap_or_default();
        return Err(ActionError::Protected(format!(
            "pid {root_pid} is protected: {reason}"
        )));
    }

    if let ActionKind::Renice(n) = action
        && !(-20..=19).contains(&n)
    {
        return Err(ActionError::Policy(format!(
            "nice {n} is out of range (-20..=19)"
        )));
    }
    let policy_error = policy_check(guard.policy, action).or_else(|| {
        let ActionKind::Renice(n) = action else {
            return None;
        };
        if guard.policy.allow_priority_raise {
            return None;
        }
        // Lowering niceness raises priority: refused unless configured.
        let raised: Vec<String> = targets
            .iter()
            .filter(|t| i32::from(n) < t.nice.unwrap_or(0))
            .map(|t| format!("{} [{}] is at nice {}", t.name, t.pid, t.nice.unwrap_or(0)))
            .collect();
        (!raised.is_empty()).then(|| {
            format!(
                "nice {n} would raise priority ({}); set `allow_priority_raise = true` under [agent]",
                raised.join(", ")
            )
        })
    });
    let mut containers: Vec<&str> = targets
        .iter()
        .filter_map(|t| t.container.as_deref())
        .collect();
    containers.sort_unstable();
    containers.dedup();
    let notes: Vec<String> = containers
        .iter()
        .filter(|_| action.frees_memory())
        .map(|c| {
            format!(
                "targets run in container {c}; stopping it with its runtime (e.g. `docker stop {c}`) is cleaner than killing its processes"
            )
        })
        .collect();
    let ttl = if guard.policy.needs_approval() {
        guard
            .policy
            .token_ttl_secs
            .max(guard.policy.approval_ttl_secs)
    } else {
        guard.policy.token_ttl_secs
    };
    let expires_at_unix = now_unix() + ttl;
    let token = (!targets.is_empty()).then(|| {
        make_token(
            secret,
            action,
            root_pid,
            include_children,
            &targets,
            expires_at_unix,
        )
    });
    Ok(ActionPlan {
        action,
        root_pid,
        include_children,
        memory_freed_bytes: if action.frees_memory() {
            targets.iter().map(|t| t.memory_bytes).sum()
        } else {
            0
        },
        targets,
        blocked,
        notes,
        allowed: policy_error.is_none(),
        policy_error,
        token,
        expires_at_unix,
    })
}

fn policy_check(policy: &AgentConfig, action: ActionKind) -> Option<String> {
    if !policy.allow_actions {
        return Some(
            "agent actions are disabled; set `allow_actions = true` under [agent] in the treetop config"
                .into(),
        );
    }
    if !policy
        .allowed_signals
        .iter()
        .any(|s| s.eq_ignore_ascii_case(action.policy_name()))
    {
        return Some(format!(
            "`{}` is not in [agent] allowed_signals",
            action.policy_name()
        ));
    }
    None
}

fn make_token(
    secret: &[u8],
    action: ActionKind,
    root: u32,
    children: bool,
    targets: &[Target],
    expires: u64,
) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    secret.hash(&mut h);
    action.hash(&mut h);
    root.hash(&mut h);
    children.hash(&mut h);
    expires.hash(&mut h);
    let mut sorted: Vec<(u32, u64)> = targets.iter().map(|t| (t.pid, t.start_time)).collect();
    sorted.sort_unstable();
    sorted.hash(&mut h);
    format!("tt-{expires}-{:016x}", h.finish())
}

/// The approval id of a token: its hash part, stable for one plan.
pub fn approval_id(token: &str) -> Option<String> {
    token_expiry(token)?;
    token.rsplit_once('-').map(|(_, h)| h.to_string())
}

/// A human's decision on an approval id, from the audit log: Some(true)
/// approved, Some(false) denied, None undecided. The latest decision wins.
pub fn decision(entries: &[AuditEntry], id: &str) -> Option<bool> {
    entries
        .iter()
        .rev()
        .filter(|e| e.approval_id.as_deref() == Some(id))
        .find_map(|e| match e.event.as_str() {
            "approved" => Some(true),
            "denied" => Some(false),
            _ => None,
        })
}

/// True once an approved request has been executed: an approval is good
/// for one execution.
pub fn approval_used(entries: &[AuditEntry], id: &str) -> bool {
    entries
        .iter()
        .any(|e| e.event == "executed" && e.approval_id.as_deref() == Some(id))
}

/// Agent requests waiting for a human: awaiting, undecided, not expired and
/// not executed since.
pub fn pending_approvals(entries: &[AuditEntry]) -> Vec<&AuditEntry> {
    let now = now_unix();
    // One pass for decisions and executions, so this stays linear.
    let settled: HashSet<&str> = entries
        .iter()
        .filter(|e| matches!(e.event.as_str(), "approved" | "denied" | "executed"))
        .filter_map(|e| e.approval_id.as_deref())
        .collect();
    let mut seen = HashSet::new();
    entries
        .iter()
        .rev()
        .filter(|e| {
            e.event == "awaiting_approval"
                && e.expires_at_unix.is_some_and(|x| x >= now)
                && e.approval_id
                    .as_deref()
                    .is_some_and(|id| !settled.contains(id) && seen.insert(id))
        })
        .collect()
}

/// Parse `tt-<expires>-<hash>`, returning the expiry.
fn token_expiry(token: &str) -> Option<u64> {
    let rest = token.strip_prefix("tt-")?;
    let (exp, hash) = rest.split_once('-')?;
    (hash.len() == 16).then_some(())?;
    exp.parse().ok()
}

/// Execute a previously planned action.
#[allow(clippy::too_many_arguments)]
pub fn execute(
    guard: &Guard,
    sys: &System,
    root_pid: u32,
    action: ActionKind,
    include_children: bool,
    token: Option<&str>,
    secret: &[u8],
    audit: &AuditLog,
    actor: Actor,
) -> Result<ActionResult, ActionError> {
    if let Some(err) = policy_check(guard.policy, action) {
        return Err(ActionError::Policy(err));
    }
    let recent = audit.executed_since(now_unix().saturating_sub(60));
    if recent >= guard.policy.max_actions_per_minute as usize {
        return Err(ActionError::RateLimited(format!(
            "rate limit: {recent} agent actions in the last minute (max_actions_per_minute = {})",
            guard.policy.max_actions_per_minute
        )));
    }

    // Re-plan against the live system: targets must be exactly what was
    // confirmed, including each process's start time (no PID reuse).
    let fresh = plan(guard, sys, root_pid, action, include_children, secret)?;
    // Every refusal the plan reports (e.g. a renice that would raise
    // priority) must also stop execution, token or not.
    if let Some(err) = &fresh.policy_error {
        return Err(ActionError::Policy(err.clone()));
    }
    let needs_approval = guard.policy.needs_approval() && actor != Actor::Tui;
    if guard.policy.require_confirmation || needs_approval {
        let token = token.ok_or_else(|| {
            ActionError::Token("a confirmation token from a dry run is required".into())
        })?;
        let expires = token_expiry(token)
            .ok_or_else(|| ActionError::Token("malformed confirmation token".into()))?;
        if expires < now_unix() {
            return Err(ActionError::Token(
                "confirmation token expired; plan again".into(),
            ));
        }
        let expected = make_token(
            secret,
            action,
            root_pid,
            include_children,
            &fresh.targets,
            expires,
        );
        if expected != token {
            return Err(ActionError::Token(
                "confirmation token does not match the current targets (a process exited, \
                 started or was replaced); plan again"
                    .into(),
            ));
        }
    }
    if fresh.targets.is_empty() {
        return Err(ActionError::Protected(
            "nothing to do: every process in scope is protected".into(),
        ));
    }
    if needs_approval {
        let id = token.and_then(approval_id).expect("token checked above");
        let entries = audit.tail(2000);
        match decision(&entries, &id) {
            Some(true) if approval_used(&entries, &id) => {
                return Err(ActionError::Token(
                    "this approval was already used; plan again and ask the user again".into(),
                ));
            }
            Some(true) => {}
            Some(false) => return Err(ActionError::Denied(id)),
            None => {
                if !entries.iter().any(|e| {
                    e.event == "awaiting_approval" && e.approval_id.as_deref() == Some(&id)
                }) {
                    let mut request = AuditEntry::awaiting(actor, &fresh, &id);
                    // The request lives as long as the token, not the re-plan.
                    request.expires_at_unix = token.and_then(token_expiry);
                    audit.append(&request);
                }
                return Err(ActionError::AwaitingApproval(id));
            }
        }
    }

    let mut outcomes = Vec::new();
    let mut freed = 0;
    for t in &fresh.targets {
        let signal = match action {
            ActionKind::Terminate => Some(Signal::Term),
            ActionKind::Kill => Some(Signal::Kill),
            ActionKind::Renice(_) => None,
        };
        let (ok, message) = match (action, signal) {
            (ActionKind::Renice(n), _) => match set_niceness(t.pid, n) {
                Ok(m) => (true, m),
                Err(e) => (false, e),
            },
            (_, Some(sig)) => match kill_process(sys, t.pid, sig) {
                KillResult::Success(pid, sig) => (true, format!("sent {sig} to {pid}")),
                KillResult::Failed(e) => (false, e),
                KillResult::NotFound(pid) => (false, format!("pid {pid} already exited")),
            },
            (_, None) => unreachable!("every non-renice action has a signal"),
        };
        if ok && action.frees_memory() {
            freed += t.memory_bytes;
        }
        outcomes.push(TargetOutcome {
            pid: t.pid,
            name: t.name.clone(),
            ok,
            message,
        });
    }
    let succeeded = outcomes.iter().filter(|o| o.ok).count();
    let result = ActionResult {
        action,
        root_pid,
        failed: outcomes.len() - succeeded,
        succeeded,
        outcomes,
        memory_freed_bytes: freed,
    };
    let mut done = AuditEntry::executed(actor, &fresh, &result);
    if needs_approval {
        done.approval_id = token.and_then(approval_id);
    }
    audit.append(&done);
    Ok(result)
}

// ---------------------------------------------------------------------------
// Audit log

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
pub struct AuditEntry {
    pub ts_unix: u64,
    pub actor: Actor,
    /// "planned" (dry run) or "executed".
    pub event: String,
    pub action: ActionKind,
    pub root_pid: u32,
    pub root_name: String,
    pub targets: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub memory_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<u64>,
    /// For approval events: the id agents wait on (the token's hash part).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    /// Advice shown with the request, e.g. the container a target runs in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl AuditEntry {
    pub fn planned(actor: Actor, plan: &ActionPlan, root_name: &str) -> Self {
        Self {
            ts_unix: now_unix(),
            actor,
            event: "planned".into(),
            action: plan.action,
            root_pid: plan.root_pid,
            root_name: root_name.into(),
            targets: plan.targets.len(),
            succeeded: 0,
            failed: 0,
            memory_bytes: plan.memory_freed_bytes,
            expires_at_unix: Some(plan.expires_at_unix),
            approval_id: None,
            notes: Vec::new(),
        }
    }

    /// An agent asked to execute a plan; a human must approve it.
    fn awaiting(actor: Actor, plan: &ActionPlan, id: &str) -> Self {
        let root_name = plan
            .targets
            .iter()
            .find(|t| t.pid == plan.root_pid)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        Self {
            event: "awaiting_approval".into(),
            approval_id: Some(id.into()),
            notes: plan.notes.clone(),
            ..Self::planned(actor, plan, &root_name)
        }
    }

    /// A human's decision on an awaiting request (from the TUI).
    pub fn decided(request: &AuditEntry, approved: bool) -> Self {
        Self {
            ts_unix: now_unix(),
            actor: Actor::Tui,
            event: if approved { "approved" } else { "denied" }.into(),
            ..request.clone()
        }
    }

    fn executed(actor: Actor, plan: &ActionPlan, result: &ActionResult) -> Self {
        let root_name = plan
            .targets
            .iter()
            .find(|t| t.pid == plan.root_pid)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        Self {
            ts_unix: now_unix(),
            actor,
            event: "executed".into(),
            action: result.action,
            root_pid: result.root_pid,
            root_name,
            targets: result.outcomes.len(),
            succeeded: result.succeeded,
            failed: result.failed,
            memory_bytes: result.memory_freed_bytes,
            expires_at_unix: None,
            approval_id: None,
            notes: Vec::new(),
        }
    }

    /// A direct (non-agent) action from the TUI.
    pub fn tui_action(action: ActionKind, pid: u32, name: &str, mem: u64, ok: bool) -> Self {
        Self {
            ts_unix: now_unix(),
            actor: Actor::Tui,
            event: "executed".into(),
            action,
            root_pid: pid,
            root_name: name.into(),
            targets: 1,
            succeeded: ok as usize,
            failed: (!ok) as usize,
            memory_bytes: if ok { mem } else { 0 },
            expires_at_unix: None,
            approval_id: None,
            notes: Vec::new(),
        }
    }
}

pub struct AuditLog {
    pub path: PathBuf,
}

impl AuditLog {
    pub fn from_policy(policy: &AgentConfig) -> Self {
        Self {
            path: policy
                .audit_log
                .clone()
                .unwrap_or_else(default_state_dir_file),
        }
    }

    pub fn append(&self, entry: &AuditEntry) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            && let Ok(line) = serde_json::to_string(entry)
        {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Most recent entries, newest last. Reads only the end of the file, so
    /// the cost does not grow with the log.
    pub fn tail(&self, limit: usize) -> Vec<AuditEntry> {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        // Entries are a few hundred bytes; allow 4 KiB each.
        let want = (limit as u64).saturating_mul(4096).max(64 * 1024);
        let start = len.saturating_sub(want);
        let mut buf = Vec::new();
        if f.seek(SeekFrom::Start(start)).is_err() || f.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&buf);
        let mut lines: Vec<&str> = text.lines().collect();
        if start > 0 && !lines.is_empty() {
            lines.remove(0); // a partial line
        }
        let mut out: Vec<AuditEntry> = lines
            .iter()
            .rev()
            .filter_map(|l| serde_json::from_str(l).ok())
            .take(limit)
            .collect();
        out.reverse();
        out
    }

    /// Agent (non-TUI) actions executed at or after `since`.
    pub fn executed_since(&self, since: u64) -> usize {
        self.tail(1000)
            .iter()
            .filter(|e| e.event == "executed" && e.actor != Actor::Tui && e.ts_unix >= since)
            .count()
    }
}

fn state_dir() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("treetop")
}

fn default_state_dir_file() -> PathBuf {
    state_dir().join("audit.jsonl")
}

/// Per-user random secret mixed into tokens (created on first use, 0600),
/// in the state directory, or the temp directory if that is not writable.
pub fn load_or_create_secret() -> Vec<u8> {
    load_or_create_secret_at(&state_dir().join("token.key"))
        .or_else(|| {
            load_or_create_secret_at(&std::env::temp_dir().join("treetop").join("token.key"))
        })
        // Nowhere writable: tokens then only verify within one process
        // (e.g. one MCP session).
        .unwrap_or_else(new_secret)
}

fn new_secret() -> Vec<u8> {
    // RandomState carries per-process random keys: unpredictable without a
    // crypto dependency (tokens are a mistake guard, not a security boundary).
    use std::hash::BuildHasher;
    (0u8..4)
        .flat_map(|i| {
            std::collections::hash_map::RandomState::new()
                .hash_one((i, now_unix(), std::process::id()))
                .to_le_bytes()
        })
        .collect()
}

/// Read the secret at `path`, creating it on first use. Creation is
/// atomic: the secret is written to a private temp file and hard-linked
/// into place, which fails if another process got there first; everyone
/// then uses the file on disk. (Writing the file directly let concurrent
/// first runs overwrite each other, so a plan and its execution could use
/// different secrets.)
fn load_or_create_secret_at(path: &std::path::Path) -> Option<Vec<u8>> {
    let read = || std::fs::read(path).ok().filter(|bytes| bytes.len() >= 16);
    if let Some(bytes) = read() {
        return Some(bytes);
    }
    let dir = path.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    let tmp = dir.join(format!(
        ".token.key.{}.{:x}",
        std::process::id(),
        u64::from_le_bytes(new_secret()[..8].try_into().ok()?)
    ));
    std::fs::write(&tmp, new_secret()).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    let linked = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => read(),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read(),
        Err(_) => None,
    }
}

/// Recent dry runs whose tokens have not expired (shown in the TUI).
pub fn pending_plans(entries: &[AuditEntry]) -> Vec<&AuditEntry> {
    let now = now_unix();
    // Executed, or handed to the human for approval (listed separately).
    let mut moved_on: HashMap<u32, u64> = HashMap::new();
    for e in entries
        .iter()
        .filter(|e| e.event == "executed" || e.event == "awaiting_approval")
    {
        let ts = moved_on.entry(e.root_pid).or_insert(0);
        *ts = (*ts).max(e.ts_unix);
    }
    entries
        .iter()
        .filter(|e| {
            e.event == "planned"
                && e.expires_at_unix.is_some_and(|x| x >= now)
                && moved_on.get(&e.root_pid).is_none_or(|ts| *ts < e.ts_unix)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::process::{ProcessInfo, ProcessState, build_process_tree_from_flat};

    fn p(pid: u32, ppid: u32, name: &str, mem: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            name: name.into(),
            command: String::new(),
            memory_bytes: mem,
            cpu_percent: 0.0,
            user_id: None,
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
            p(1, 0, "init", 1),
            p(100, 1, "sshd", 5),
            p(200, 1, "agent-shell", 10),
            p(201, 200, "treetop", 10),
            p(300, 1, "chrome", 300),
            p(301, 300, "chrome", 100),
            p(302, 301, "chrome", 50),
            p(400, 1, "postgres", 80),
        ])
    }

    fn allow_all() -> AgentConfig {
        AgentConfig {
            allow_actions: true,
            allowed_signals: vec!["term".into(), "kill".into()],
            protected: vec!["postgres".into()],
            ..Default::default()
        }
    }

    fn guard<'a>(t: &'a ProcessTree, pol: &'a AgentConfig) -> Guard<'a> {
        Guard {
            tree: t,
            policy: pol,
            self_pid: 201,
        }
    }

    #[test]
    fn plan_includes_children_first_and_sums_memory() {
        let t = tree();
        let pol = allow_all();
        let sys = System::new();
        let plan = plan(
            &guard(&t, &pol),
            &sys,
            300,
            ActionKind::Terminate,
            true,
            b"k",
        )
        .unwrap();
        let pids: Vec<u32> = plan.targets.iter().map(|x| x.pid).collect();
        assert_eq!(pids, vec![302, 301, 300]);
        assert_eq!(plan.memory_freed_bytes, 450);
        assert!(plan.allowed);
        assert!(plan.token.as_deref().unwrap().starts_with("tt-"));
    }

    #[test]
    fn renice_needs_permission_and_only_lowers_priority_by_default() {
        // A PID no OS hands out, so the current niceness is unknown (0).
        const GHOST: u32 = 3_999_999;
        let t = build_process_tree_from_flat(vec![p(1, 0, "init", 1), p(GHOST, 1, "worker", 10)]);
        let sys = System::new();
        let mut pol = allow_all();

        let plan5 = plan(
            &guard(&t, &pol),
            &sys,
            GHOST,
            ActionKind::Renice(5),
            false,
            b"k",
        )
        .unwrap();
        assert!(plan5.policy_error.unwrap().contains("renice"));

        pol.allowed_signals.push("renice".into());
        let plan5 = plan(
            &guard(&t, &pol),
            &sys,
            GHOST,
            ActionKind::Renice(5),
            false,
            b"k",
        )
        .unwrap();
        assert!(plan5.allowed, "{:?}", plan5.policy_error);
        assert_eq!(plan5.memory_freed_bytes, 0, "renice frees nothing");

        let raise = plan(
            &guard(&t, &pol),
            &sys,
            GHOST,
            ActionKind::Renice(-5),
            false,
            b"k",
        )
        .unwrap();
        assert!(raise.policy_error.unwrap().contains("allow_priority_raise"));
        pol.allow_priority_raise = true;
        let raise = plan(
            &guard(&t, &pol),
            &sys,
            GHOST,
            ActionKind::Renice(-5),
            false,
            b"k",
        )
        .unwrap();
        assert!(raise.allowed);

        assert!(matches!(
            plan(
                &guard(&t, &pol),
                &sys,
                GHOST,
                ActionKind::Renice(40),
                false,
                b"k"
            ),
            Err(ActionError::Policy(_))
        ));
        // Tokens differ per niceness, so a plan for 5 cannot run as 10.
        let a = plan(
            &guard(&t, &pol),
            &sys,
            GHOST,
            ActionKind::Renice(5),
            false,
            b"k",
        )
        .unwrap();
        let b = plan(
            &guard(&t, &pol),
            &sys,
            GHOST,
            ActionKind::Renice(10),
            false,
            b"k",
        )
        .unwrap();
        assert_ne!(a.token, b.token);
    }

    #[test]
    fn execute_refuses_a_priority_raise_even_with_its_token() {
        const GHOST: u32 = 3_999_998;
        let t = build_process_tree_from_flat(vec![p(1, 0, "init", 1), p(GHOST, 1, "w", 10)]);
        let sys = System::new();
        let mut pol = allow_all();
        pol.allowed_signals.push("renice".into());
        let g = guard(&t, &pol);
        let action = ActionKind::Renice(-5);
        let plan = plan(&g, &sys, GHOST, action, false, b"k").unwrap();
        assert!(!plan.allowed);
        let dir = std::env::temp_dir().join(format!("tt-raise-{}", std::process::id()));
        let audit = AuditLog {
            path: dir.join("audit.jsonl"),
        };
        let r = execute(
            &g,
            &sys,
            GHOST,
            action,
            false,
            plan.token.as_deref(),
            b"k",
            &audit,
            Actor::Cli,
        );
        assert!(
            matches!(&r, Err(ActionError::Policy(m)) if m.contains("allow_priority_raise")),
            "{r:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tui_approval_gates_agent_execution() {
        const GHOST: u32 = 3_999_997;
        const OTHER: u32 = 3_999_996;
        let t = build_process_tree_from_flat(vec![
            p(1, 0, "init", 1),
            p(GHOST, 1, "w", 10),
            p(OTHER, 1, "x", 10),
        ]);
        let sys = System::new();
        let mut pol = allow_all();
        pol.approval = "tui".into();
        let g = guard(&t, &pol);
        let dir = std::env::temp_dir().join(format!("tt-approval-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let audit = AuditLog {
            path: dir.join("audit.jsonl"),
        };
        let run = |pid: u32, token: &str, actor: Actor| {
            execute(
                &g,
                &sys,
                pid,
                ActionKind::Terminate,
                false,
                Some(token),
                b"k",
                &audit,
                actor,
            )
        };

        let plan_a = plan(&g, &sys, GHOST, ActionKind::Terminate, false, b"k").unwrap();
        assert!(
            plan_a.expires_at_unix >= now_unix() + pol.approval_ttl_secs - 1,
            "approval mode uses the longer ttl"
        );
        let tok_a = plan_a.token.unwrap();
        let id = match run(GHOST, &tok_a, Actor::Mcp) {
            Err(ActionError::AwaitingApproval(id)) => id,
            other => panic!("expected awaiting, got {other:?}"),
        };
        assert_eq!(approval_id(&tok_a).as_deref(), Some(id.as_str()));
        // Retrying while undecided does not log a second request.
        assert!(matches!(
            run(GHOST, &tok_a, Actor::Mcp),
            Err(ActionError::AwaitingApproval(_))
        ));
        let entries = audit.tail(100);
        assert_eq!(pending_approvals(&entries).len(), 1);
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.event == "awaiting_approval")
                .count(),
            1
        );

        // Approving plan A does not unlock plan B.
        let tok_b = plan(&g, &sys, OTHER, ActionKind::Terminate, false, b"k")
            .unwrap()
            .token
            .unwrap();
        let request = pending_approvals(&entries)[0].clone();
        audit.append(&AuditEntry::decided(&request, true));
        assert!(pending_approvals(&audit.tail(100)).is_empty());
        assert!(
            run(GHOST, &tok_a, Actor::Mcp).is_ok(),
            "approved plan executes"
        );
        // ... once: the same approval does not run it again.
        assert!(matches!(
            run(GHOST, &tok_a, Actor::Mcp),
            Err(ActionError::Token(m)) if m.contains("already used")
        ));
        // The request expires with its token, not with the re-plan.
        let req = audit
            .tail(100)
            .into_iter()
            .find(|e| e.event == "awaiting_approval")
            .unwrap();
        assert_eq!(req.expires_at_unix, token_expiry(&tok_a));
        assert!(matches!(
            run(OTHER, &tok_b, Actor::Mcp),
            Err(ActionError::AwaitingApproval(_))
        ));

        // Denied stays denied.
        let req_b = pending_approvals(&audit.tail(100))[0].clone();
        assert_eq!(req_b.root_pid, OTHER);
        audit.append(&AuditEntry::decided(&req_b, false));
        assert!(matches!(
            run(OTHER, &tok_b, Actor::Mcp),
            Err(ActionError::Denied(_))
        ));

        // Token mode (the default) never waits.
        pol.approval = "token".into();
        let g2 = guard(&t, &pol);
        let tok_d = plan(&g2, &sys, OTHER, ActionKind::Terminate, false, b"k")
            .unwrap()
            .token
            .unwrap();
        let r = execute(
            &g2,
            &sys,
            OTHER,
            ActionKind::Terminate,
            false,
            Some(&tok_d),
            b"k",
            &audit,
            Actor::Mcp,
        );
        assert!(r.is_ok(), "token mode never waits: {r:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn container_targets_get_a_note() {
        let mut web = p(500, 1, "nginx", 40);
        web.extras.container = Some(crate::system::containers::ContainerInfo {
            runtime: "docker",
            id: "0123456789abcdef".into(),
            name: Some("web".into()),
        });
        let t = build_process_tree_from_flat(vec![p(1, 0, "init", 1), web]);
        let pol = allow_all();
        let sys = System::new();
        let plan = plan(
            &guard(&t, &pol),
            &sys,
            500,
            ActionKind::Terminate,
            false,
            b"k",
        )
        .unwrap();
        assert_eq!(plan.targets[0].container.as_deref(), Some("web"));
        assert!(
            plan.notes[0].contains("docker stop web"),
            "{:?}",
            plan.notes
        );
    }

    #[test]
    fn protected_processes_are_refused() {
        let t = tree();
        let pol = allow_all();
        let sys = System::new();
        let g = guard(&t, &pol);
        for (pid, needle) in [
            (1, "system root"),
            (100, "protected system process"),
            (200, "ancestor of the caller"),
            (201, "treetop itself"),
            (400, "protected by config"),
        ] {
            match plan(&g, &sys, pid, ActionKind::Kill, false, b"k") {
                Err(ActionError::Protected(m)) => assert!(m.contains(needle), "{pid}: {m}"),
                other => panic!("{pid} should be protected, got {other:?}"),
            }
        }
    }

    #[test]
    fn default_policy_plans_but_does_not_allow() {
        let t = tree();
        let pol = AgentConfig::default();
        let sys = System::new();
        let plan = plan(
            &guard(&t, &pol),
            &sys,
            300,
            ActionKind::Terminate,
            false,
            b"k",
        )
        .unwrap();
        assert!(!plan.allowed);
        assert!(plan.policy_error.unwrap().contains("allow_actions"));
    }

    #[test]
    fn kill_needs_explicit_signal_permission() {
        let t = tree();
        let pol = AgentConfig {
            allow_actions: true,
            ..Default::default()
        };
        let sys = System::new();
        let plan = plan(&guard(&t, &pol), &sys, 300, ActionKind::Kill, false, b"k").unwrap();
        assert!(!plan.allowed);
        assert!(plan.policy_error.unwrap().contains("allowed_signals"));
    }

    #[test]
    fn token_binds_targets_and_secret() {
        let targets = vec![Target {
            pid: 5,
            name: "x".into(),
            memory_bytes: 1,
            container: None,
            nice: None,
            start_time: 100,
        }];
        let a = make_token(b"k", ActionKind::Terminate, 5, false, &targets, 99);
        let b = make_token(b"other", ActionKind::Terminate, 5, false, &targets, 99);
        let mut reused = targets.clone();
        reused[0].start_time = 200; // same pid, different process
        let c = make_token(b"k", ActionKind::Terminate, 5, false, &reused, 99);
        let d = make_token(b"k", ActionKind::Kill, 5, false, &targets, 99);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_eq!(token_expiry(&a), Some(99));
        assert_eq!(token_expiry("nope"), None);
    }

    #[test]
    fn execute_refuses_without_valid_token_and_audit_counts_rate() {
        let dir = std::env::temp_dir().join(format!("treetop-audit-{}", std::process::id()));
        let audit = AuditLog {
            path: dir.join("audit.jsonl"),
        };
        let t = tree();
        let pol = allow_all();
        let sys = System::new();
        let g = guard(&t, &pol);
        let err = execute(
            &g,
            &sys,
            300,
            ActionKind::Terminate,
            false,
            None,
            b"k",
            &audit,
            Actor::Cli,
        )
        .unwrap_err();
        assert!(matches!(err, ActionError::Token(_)), "{err}");
        let err = execute(
            &g,
            &sys,
            300,
            ActionKind::Terminate,
            false,
            Some("tt-1-0000000000000000"),
            b"k",
            &audit,
            Actor::Cli,
        )
        .unwrap_err();
        assert!(err.to_string().contains("expired"), "{err}");

        // Rate limit is read from the audit log.
        let limited = AgentConfig {
            max_actions_per_minute: 0,
            ..allow_all()
        };
        let g2 = guard(&t, &limited);
        let err = execute(
            &g2,
            &sys,
            300,
            ActionKind::Terminate,
            false,
            None,
            b"k",
            &audit,
            Actor::Cli,
        )
        .unwrap_err();
        assert!(matches!(err, ActionError::RateLimited(_)), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_first_use_agrees_on_one_secret() {
        for round in 0..20 {
            let dir =
                std::env::temp_dir().join(format!("treetop-secret-{}-{round}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("token.key");
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let (path, barrier) = (path.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        load_or_create_secret_at(&path).unwrap()
                    })
                })
                .collect();
            let secrets: HashSet<Vec<u8>> =
                handles.into_iter().map(|h| h.join().unwrap()).collect();
            let on_disk = std::fs::read(&path).unwrap();
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(
                secrets.len(),
                1,
                "round {round}: callers got different secrets"
            );
            assert!(
                secrets.contains(&on_disk),
                "round {round}: file differs from what callers use"
            );
        }
    }

    #[test]
    fn audit_round_trip_and_pending() {
        let dir = std::env::temp_dir().join(format!("treetop-audit2-{}", std::process::id()));
        let audit = AuditLog {
            path: dir.join("audit.jsonl"),
        };
        let t = tree();
        let pol = allow_all();
        let sys = System::new();
        let plan = plan(
            &guard(&t, &pol),
            &sys,
            300,
            ActionKind::Terminate,
            false,
            b"k",
        )
        .unwrap();
        audit.append(&AuditEntry::planned(Actor::Mcp, &plan, "chrome"));
        let entries = audit.tail(10);
        assert_eq!(entries.len(), 1);
        assert_eq!(pending_plans(&entries).len(), 1);
        assert_eq!(audit.executed_since(0), 0);
        // Once handed to the human it is listed under approvals instead.
        let mut waiting = AuditEntry::awaiting(Actor::Mcp, &plan, "abc");
        waiting.ts_unix += 1;
        audit.append(&waiting);
        assert!(pending_plans(&audit.tail(10)).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tail_reads_the_end_of_a_long_log() {
        let dir = std::env::temp_dir().join(format!("tt-tail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let audit = AuditLog {
            path: dir.join("audit.jsonl"),
        };
        for pid in 0..3000u32 {
            audit.append(&AuditEntry::tui_action(
                ActionKind::Terminate,
                pid,
                "w",
                0,
                true,
            ));
        }
        let last = audit.tail(5);
        let pids: Vec<u32> = last.iter().map(|e| e.root_pid).collect();
        assert_eq!(pids, vec![2995, 2996, 2997, 2998, 2999]);
        assert_eq!(audit.tail(10_000).len(), 3000);
        let _ = std::fs::remove_dir_all(dir);
    }
}
