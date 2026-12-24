//! Memory-aware admission: may one more Claude session start in this workspace?
//!
//! A crow's sandbox is one sbx microVM with a fixed memory size (4 GB by default). Every
//! session in it (planner, builder, reviewer, or a session the user opened)
//! shares that memory. We estimate rather than measure: a fixed base for the
//! VM plus a per-session cost, with a limit under the total so a burst of
//! sub-agents doesn't push the VM into swap or the OOM killer.

use crate::config::Memory;

#[derive(Debug, PartialEq)]
pub enum Admit {
    Yes { est_gb: f64 },
    No { reason: String },
}

pub fn admit(m: &Memory, running: usize, external: usize) -> Admit {
    let sessions = running + external;
    if sessions >= m.max_sessions {
        return Admit::No { reason: format!("{sessions} of {} sessions already running", m.max_sessions) };
    }
    let est = m.base_gb + m.per_session_gb * (sessions + 1) as f64;
    if est > m.limit_gb + 1e-9 {
        return Admit::No {
            reason: format!("one more session would use about {est:.1} GB of the {:.1} GB limit ({:.0} GB VM)", m.limit_gb, m.total_gb),
        };
    }
    Admit::Yes { est_gb: est }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_allow_four_sessions_in_4gb() {
        let m = Memory::default(); // 4 GB VM, 0.8 base, 0.6/session, 3.4 limit, max 5
        assert_eq!(admit(&m, 0, 0), Admit::Yes { est_gb: 1.4 });
        assert!(matches!(admit(&m, 3, 0), Admit::Yes { .. }));
        match admit(&m, 4, 0) {
            Admit::No { reason } => assert!(reason.contains("3.8 GB"), "{reason}"),
            other => panic!("{other:?}"),
        }
        // Sessions the user opened by hand count too.
        assert!(matches!(admit(&m, 2, 2), Admit::No { .. }));
    }

    #[test]
    fn hard_session_cap() {
        let m = Memory { total_gb: 64.0, base_gb: 0.0, per_session_gb: 0.1, limit_gb: 60.0, max_sessions: 2 };
        assert!(matches!(admit(&m, 1, 0), Admit::Yes { .. }));
        assert!(matches!(admit(&m, 2, 0), Admit::No { .. }));
    }
}
