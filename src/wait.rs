//! `treetop wait --until COND`: block until the system reaches a state.
//!
//! Lets an agent wait for "memory back under 70%" or "that build exited"
//! without writing a polling loop. Several conditions are AND-ed.
//!
//! Grammar:
//!   mem<70%  mem>=90%  swap<50%  cpu<20%       system-wide percentages
//!   gone:PID                                   the process has exited
//!   running:NAME                               a process name contains NAME
//!   pid-mem:PID<500MB  pid-cpu:PID<5%          one process (gone = false)
//!   approved:ID                                a human approved request ID
//!                                              in the TUI (denied = exit 1)

use serde::Serialize;

use crate::system::snapshot::SystemSnapshot;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmp {
    Lt,
    Le,
    Gt,
    Ge,
}

impl Cmp {
    fn test(self, a: f64, b: f64) -> bool {
        match self {
            Self::Lt => a < b,
            Self::Le => a <= b,
            Self::Gt => a > b,
            Self::Ge => a >= b,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Kind {
    Mem,
    Swap,
    Cpu,
    Gone(u32),
    Running(String),
    PidMem(u32),
    PidCpu(u32),
    Approved(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub text: String,
    kind: Kind,
    cmp: Cmp,
    value: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ConditionStatus {
    pub condition: String,
    pub met: bool,
    pub current: String,
}

fn split_cmp(s: &str) -> Option<(&str, Cmp, &str)> {
    for (op, cmp) in [
        ("<=", Cmp::Le),
        (">=", Cmp::Ge),
        ("<", Cmp::Lt),
        (">", Cmp::Gt),
    ] {
        if let Some((l, r)) = s.split_once(op) {
            return Some((l.trim(), cmp, r.trim()));
        }
    }
    None
}

fn parse_pct(s: &str) -> Result<f64, String> {
    s.trim_end_matches('%')
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("expected a percentage, got `{s}`"))
}

fn parse_size_mb(s: &str) -> Result<f64, String> {
    let lower = s.to_ascii_lowercase();
    let (num, mult) = if let Some(n) = lower.strip_suffix("gb") {
        (n, 1024.0)
    } else if let Some(n) = lower.strip_suffix("mb") {
        (n, 1.0)
    } else {
        (lower.as_str(), 1.0)
    };
    num.trim()
        .parse::<f64>()
        .map(|n| n * mult)
        .map_err(|_| format!("expected a size like 500MB or 2GB, got `{s}`"))
}

fn parse_pid(s: &str) -> Result<u32, String> {
    s.trim()
        .parse()
        .map_err(|_| format!("expected a pid, got `{s}`"))
}

impl Condition {
    pub fn parse(text: &str) -> Result<Self, String> {
        let t = text.trim();
        let mk = |kind, cmp, value| {
            Ok(Condition {
                text: t.to_string(),
                kind,
                cmp,
                value,
            })
        };
        if let Some(pid) = t.strip_prefix("gone:") {
            return mk(Kind::Gone(parse_pid(pid)?), Cmp::Ge, 0.0);
        }
        if let Some(id) = t.strip_prefix("approved:") {
            let id = id.trim();
            if id.is_empty() {
                return Err("approved: needs an approval id".into());
            }
            return mk(Kind::Approved(id.to_string()), Cmp::Ge, 0.0);
        }
        if let Some(name) = t.strip_prefix("running:") {
            if name.trim().is_empty() {
                return Err("running: needs a name".into());
            }
            return mk(Kind::Running(name.trim().to_lowercase()), Cmp::Ge, 0.0);
        }
        let (lhs, cmp, rhs) = split_cmp(t).ok_or_else(|| {
            format!("`{t}`: expected e.g. mem<70%, gone:1234, running:node, pid-mem:1234<500MB")
        })?;
        if let Some(pid) = lhs.strip_prefix("pid-mem:") {
            return mk(Kind::PidMem(parse_pid(pid)?), cmp, parse_size_mb(rhs)?);
        }
        if let Some(pid) = lhs.strip_prefix("pid-cpu:") {
            return mk(Kind::PidCpu(parse_pid(pid)?), cmp, parse_pct(rhs)?);
        }
        let kind = match lhs {
            "mem" | "memory" => Kind::Mem,
            "swap" => Kind::Swap,
            "cpu" => Kind::Cpu,
            other => return Err(format!("unknown metric `{other}` in `{t}`")),
        };
        mk(kind, cmp, parse_pct(rhs)?)
    }

    /// The approval id this condition waits on, if it is `approved:ID`.
    pub fn approval_id(&self) -> Option<&str> {
        match &self.kind {
            Kind::Approved(id) => Some(id),
            _ => None,
        }
    }

    /// Evaluate against a snapshot; `decision` answers `approved:` ids
    /// (Some(true) approved, Some(false) denied, None undecided).
    pub fn evaluate_with(
        &self,
        s: &SystemSnapshot,
        decision: impl Fn(&str) -> Option<bool>,
    ) -> ConditionStatus {
        if let Kind::Approved(id) = &self.kind {
            let (met, current) = match decision(id) {
                Some(true) => (true, format!("{id} approved")),
                Some(false) => (false, format!("{id} denied")),
                None => (false, format!("{id} awaiting approval")),
            };
            return ConditionStatus {
                condition: self.text.clone(),
                met,
                current,
            };
        }
        self.evaluate(s)
    }

    pub fn evaluate(&self, s: &SystemSnapshot) -> ConditionStatus {
        let pct = |a: u64, b: u64| {
            if b == 0 {
                0.0
            } else {
                a as f64 / b as f64 * 100.0
            }
        };
        let procs = &s.process_tree.processes;
        let (met, current) = match &self.kind {
            Kind::Mem => {
                let v = pct(s.memory_used, s.memory_total);
                (self.cmp.test(v, self.value), format!("mem {v:.1}%"))
            }
            Kind::Swap => {
                let v = pct(s.swap_used, s.swap_total);
                (self.cmp.test(v, self.value), format!("swap {v:.1}%"))
            }
            Kind::Cpu => {
                let v = s.cpu_usage_percent as f64;
                (self.cmp.test(v, self.value), format!("cpu {v:.1}%"))
            }
            Kind::Gone(pid) => match procs.get(pid) {
                Some(p) => (false, format!("{} [{pid}] still running", p.name)),
                None => (true, format!("{pid} has exited")),
            },
            Kind::Running(name) => {
                let found = procs
                    .values()
                    .find(|p| p.name.to_lowercase().contains(name.as_str()));
                match found {
                    Some(p) => (true, format!("{} [{}] is running", p.name, p.pid)),
                    None => (false, format!("no process matching `{name}`")),
                }
            }
            Kind::PidMem(pid) => match procs.get(pid) {
                Some(p) => {
                    let mb = p.memory_bytes as f64 / (1024.0 * 1024.0);
                    (
                        self.cmp.test(mb, self.value),
                        format!("{} [{pid}] {mb:.0} MB", p.name),
                    )
                }
                None => (false, format!("{pid} has exited")),
            },
            Kind::PidCpu(pid) => match procs.get(pid) {
                Some(p) => {
                    let v = p.cpu_percent as f64;
                    (
                        self.cmp.test(v, self.value),
                        format!("{} [{pid}] {v:.1}% CPU", p.name),
                    )
                }
                None => (false, format!("{pid} has exited")),
            },
            Kind::Approved(id) => (false, format!("{id} needs the audit log")),
        };
        ConditionStatus {
            condition: self.text.clone(),
            met,
            current,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::process::{ProcessInfo, ProcessState, build_process_tree_from_flat};

    fn snap() -> SystemSnapshot {
        let p = ProcessInfo {
            pid: 42,
            ppid: 1,
            name: "node".into(),
            command: String::new(),
            memory_bytes: 300 * 1024 * 1024,
            cpu_percent: 12.0,
            user_id: None,
            group_id: None,
            status: ProcessState::Running,
            children: vec![],
            group_name: None,
            priority: None,
            io_stats: None,
            extras: Default::default(),
        };
        SystemSnapshot {
            cpu_usage_percent: 35.0,
            memory_total: 1000,
            memory_used: 650,
            swap_total: 0,
            swap_used: 0,
            cpu_per_core: vec![],
            load_average: [0.0; 3],
            process_tree: build_process_tree_from_flat(vec![p]),
        }
    }

    fn met(c: &str) -> bool {
        Condition::parse(c).unwrap().evaluate(&snap()).met
    }

    #[test]
    fn system_metrics() {
        assert!(met("mem<70%"));
        assert!(!met("mem>=70%"));
        assert!(met("cpu < 50"));
        assert!(met("swap<=0%"));
    }

    #[test]
    fn process_conditions() {
        assert!(met("gone:7"));
        assert!(!met("gone:42"));
        assert!(met("running:NODE"));
        assert!(!met("running:python"));
        assert!(met("pid-mem:42<500MB"));
        assert!(!met("pid-mem:42<0.25GB"));
        assert!(met("pid-cpu:42>10%"));
        assert!(
            !met("pid-mem:7<500MB"),
            "an exited pid never meets a threshold"
        );
    }

    #[test]
    fn bad_conditions_explain_themselves() {
        for bad in [
            "",
            "mem",
            "disk<5%",
            "gone:abc",
            "pid-mem:42<lots",
            "running:",
        ] {
            assert!(Condition::parse(bad).is_err(), "{bad} should fail");
        }
        assert!(
            Condition::parse("load<1")
                .unwrap_err()
                .contains("unknown metric")
        );
    }
}
