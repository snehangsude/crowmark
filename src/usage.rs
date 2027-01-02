//! A crow's agent sandboxes up close: how busy each one is (CPU, memory),
//! which Claude sessions run in it, and the two decisions about them that
//! Crowmark makes on its own: make another sandbox (all are full and a card
//! waits) and stop an extra one that's been idle. Parsing and decisions are
//! pure; `app.rs` runs the sampling and acts on them.
//!
//! One `sbx exec` per running sandbox per interval runs `SAMPLE_SCRIPT`
//! (coreutils, grep and pgrep only: what a minimal Linux VM has). A stopped
//! or held sandbox is never sampled: `sbx exec` would start it.

use std::time::Duration;

/// Marks the script, so a fake sbx can recognise it.
pub const SAMPLE_MARK: &str = ": crowmark-sample";

/// What runs inside a sandbox to sample it. First it clears pidfiles whose
/// process is gone (a run removes its own; versions before 0.1.7 and a killed
/// sandbox left them, and a reused pid would pass for Crowmark's). Only ones
/// over 10 minutes old: a new one may not hold its pid yet. (No process per
/// file: there can be thousands.) Sections: the `cpu` line of
/// /proc/stat twice, a quarter second apart; MemTotal/MemAvailable; the
/// pids in Crowmark's run pidfiles (its own sessions: the pid is claude's,
/// or for headless runs `timeout`'s, claude's parent); then every claude
/// process as `pid<TAB>ppid<TAB>cwd`.
pub const SAMPLE_SCRIPT: &str = concat!(
    ": crowmark-sample\n",
    "echo @stat; head -n1 /proc/stat; sleep 0.25; head -n1 /proc/stat\n",
    "echo @mem; grep -E '^(MemTotal|MemAvailable|MemFree):' /proc/meminfo\n",
    "find /tmp -maxdepth 1 -name 'crowmark-run-*.pid' -type f -mmin +10 2>/dev/null | while read -r f; do p=; read -r p < \"$f\"; [ -d \"/proc/${p:-none}\" ] || printf '%s\\0' \"$f\"; done 2>/dev/null | xargs -0 -r rm -f\n",
    "echo @ours; cat /tmp/crowmark-run-*.pid 2>/dev/null\n",
    "echo @procs; for p in $(pgrep -x claude 2>/dev/null); do ",
    "printf '%s\\t%s\\t%s\\n' \"$p\" \"$(cut -d' ' -f4 /proc/$p/stat 2>/dev/null)\" \"$(readlink /proc/$p/cwd 2>/dev/null)\"; done\n",
    "true\n",
);

/// At most this much of the script's output is kept.
pub const SAMPLE_CAP: usize = 64 * 1024;

/// One claude process inside a sandbox.
#[derive(Debug, Clone, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub cwd: Option<String>,
}

/// One sample of a sandbox.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sample {
    pub cpu_pct: Option<f64>,
    pub mem_used_gb: Option<f64>,
    pub mem_total_gb: Option<f64>,
    /// Pids Crowmark's runs and sessions wrote to their pidfiles.
    pub ours: Vec<u32>,
    pub procs: Vec<Proc>,
}

impl Sample {
    /// Every claude process in the sandbox.
    pub fn claude_total(&self) -> usize {
        self.procs.len()
    }

    /// Claude processes Crowmark didn't start (not in a pidfile, nor a child
    /// of one).
    pub fn not_ours(&self) -> Vec<&Proc> {
        self.procs.iter().filter(|p| !self.ours.contains(&p.pid) && !p.ppid.is_some_and(|pp| self.ours.contains(&pp))).collect()
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// CPU busy % between two `cpu …` lines of /proc/stat (all CPUs: 100 = all busy).
pub fn cpu_pct(a: &str, b: &str) -> Option<f64> {
    let nums = |l: &str| -> Option<Vec<u64>> {
        let mut it = l.split_whitespace();
        if it.next()? != "cpu" {
            return None;
        }
        let v: Vec<u64> = it.map(|x| x.parse().ok()).collect::<Option<_>>()?;
        (v.len() >= 4).then_some(v)
    };
    let (a, b) = (nums(a)?, nums(b)?);
    // user nice system idle iowait irq softirq steal (guest time is already in user).
    let total = |v: &[u64]| v.iter().take(8).sum::<u64>();
    let idle = |v: &[u64]| v[3] + v.get(4).copied().unwrap_or(0);
    let dt = total(&b).checked_sub(total(&a))?;
    let di = idle(&b).checked_sub(idle(&a))?;
    if dt == 0 {
        return Some(0.0);
    }
    Some(round2((dt.saturating_sub(di)) as f64 * 100.0 / dt as f64).clamp(0.0, 100.0))
}

/// The script's output → a sample. Whatever is missing or garbled is None
/// (or left out), never an error: a sandbox may lack /proc/meminfo's
/// newer fields, or pgrep.
pub fn parse_sample(out: &str) -> Sample {
    let mut s = Sample::default();
    let mut section = "";
    let mut stat: Vec<&str> = Vec::new();
    let (mut total_kb, mut avail_kb, mut free_kb) = (None, None, None);
    for line in out.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(name) = line.strip_prefix('@') {
            section = match name.trim() { "stat" => "stat", "mem" => "mem", "ours" => "ours", "procs" => "procs", _ => "" };
            continue;
        }
        match section {
            "stat" if line.starts_with("cpu ") => stat.push(line),
            "mem" => {
                let mut it = line.split_whitespace();
                let (Some(k), Some(v)) = (it.next(), it.next().and_then(|v| v.parse::<f64>().ok())) else { continue };
                match k {
                    "MemTotal:" => total_kb = Some(v),
                    "MemAvailable:" => avail_kb = Some(v),
                    "MemFree:" => free_kb = Some(v),
                    _ => {}
                }
            }
            "ours" => s.ours.extend(line.split_whitespace().filter_map(|p| p.parse::<u32>().ok())),
            "procs" => {
                let mut f = line.splitn(3, '\t');
                let Some(pid) = f.next().and_then(|p| p.trim().parse::<u32>().ok()) else { continue };
                let ppid = f.next().and_then(|p| p.trim().parse::<u32>().ok());
                let cwd = f.next().map(str::trim).filter(|c| !c.is_empty()).map(str::to_string);
                if !s.procs.iter().any(|p| p.pid == pid) {
                    s.procs.push(Proc { pid, ppid, cwd });
                }
            }
            _ => {}
        }
    }
    if stat.len() >= 2 {
        s.cpu_pct = cpu_pct(stat[0], stat[1]);
    }
    const KB_PER_GB: f64 = 1024.0 * 1024.0;
    if let Some(t) = total_kb.filter(|t| *t > 0.0) {
        s.mem_total_gb = Some(round2(t / KB_PER_GB));
        if let Some(a) = avail_kb.or(free_kb) {
            s.mem_used_gb = Some(round2((t - a).max(0.0) / KB_PER_GB));
        }
    }
    s
}

/// A session's working folder → what to call it: the card's tree name for
/// `…/crow-<n>/trees/<tree>/…`, the repo for `…/crow-<n>/<repo>/…`, `.` for
/// the crow's folder itself; any other path as it is.
pub fn folder_name(cwd: &str, crow: u32) -> String {
    let mark = format!("/crow-{crow}");
    let Some(i) = cwd.rfind(&mark).filter(|i| {
        let rest = &cwd[i + mark.len()..];
        rest.is_empty() || rest.starts_with('/')
    }) else {
        return cwd.to_string();
    };
    let mut parts = cwd[i + mark.len()..].split('/').filter(|p| !p.is_empty());
    match parts.next() {
        None => ".".into(),
        Some("trees") => parts.next().map(str::to_string).unwrap_or_else(|| "trees".into()),
        Some(repo) => repo.to_string(),
    }
}

/// Sessions one sandbox can hold, by admission's rules (the session cap,
/// and the memory estimate within the limit).
pub fn capacity(m: &crate::config::Memory) -> usize {
    let by_mem = if m.per_session_gb > 0.0 { ((m.limit_gb - m.base_gb) / m.per_session_gb + 1e-9).floor().max(0.0) as usize } else { m.max_sessions };
    m.max_sessions.min(by_mem)
}

/// The agent number the next sandbox gets: the lowest free one from 2, if
/// the crow has fewer than `max` agents.
pub fn next_agent(existing: &[u32], max: u32) -> Option<u32> {
    if existing.len() as u32 >= max {
        return None;
    }
    (2u32..).find(|n| !existing.contains(n))
}

/// What the dispatcher knows when a queued card found no room.
#[derive(Debug, Clone, Default)]
pub struct GrowCheck {
    pub max_sandboxes: u32,
    /// Agent numbers the crow has (as listed).
    pub existing: Vec<u32>,
    /// Every one of them said no to one more session.
    pub all_full: bool,
    pub held: bool,
    pub paused: bool,
    /// sbx can't list sandboxes right now, or the crow wasn't listed yet.
    pub listing_unsure: bool,
    /// A sandbox is already being made for this crow.
    pub in_flight: bool,
    /// The last attempt failed recently: wait before trying again.
    pub backing_off: bool,
}

/// Make another agent sandbox? Some(its number), or None.
pub fn grow(c: &GrowCheck) -> Option<u32> {
    if c.held || c.paused || c.in_flight || c.backing_off || c.listing_unsure || !c.all_full || c.existing.is_empty() {
        return None;
    }
    next_agent(&c.existing, c.max_sandboxes)
}

/// May this agent sandbox be stopped for idleness at all? Never agent 1;
/// agents 2+ of a crow that may grow, and any sandbox Crowmark made itself.
pub fn idle_stoppable(n: u32, auto: bool, max_sandboxes: u32) -> bool {
    n > 1 && (auto || max_sandboxes > 1)
}

/// Is a running, stoppable sandbox idle now? No sessions of ours and no
/// claude process at all in its last sample (no sample yet: not known, so no).
pub fn is_idle(ours: usize, sampled_claude: Option<usize>) -> bool {
    ours == 0 && sampled_claude == Some(0)
}

fn secs_env(name: &str, default: u64) -> Duration {
    Duration::from_secs_f64(std::env::var(name).ok().and_then(|v| v.parse::<f64>().ok()).filter(|v| *v > 0.0).unwrap_or(default as f64))
}

/// How long an extra sandbox may sit idle before it's stopped
/// (`CROWMARK_IDLE_STOP_SECS`, default 10 minutes; tests shorten it).
pub fn idle_stop_after() -> Duration {
    secs_env("CROWMARK_IDLE_STOP_SECS", 600)
}

/// How often each running agent sandbox is sampled (`CROWMARK_SAMPLE_SECS`, default 10 s).
pub fn sample_every() -> Duration {
    secs_env("CROWMARK_SAMPLE_SECS", 10)
}

/// After a failed attempt to make a sandbox, wait this long before the next.
pub const GROW_BACKOFF: Duration = Duration::from_secs(300);

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "@stat\ncpu  100 0 100 800 0 0 0 0 0 0\ncpu  130 5 115 845 5 0 0 0 0 0\n@mem\nMemTotal:        4028000 kB\nMemFree:          100000 kB\nMemAvailable:    2980000 kB\n@ours\n412\n77\n@procs\n412\t400\t/home/me/crowmark/web/crow-1/trees/cm-ab12\n500\t412\t/home/me/crowmark/web/crow-1/trees/cm-ab12\n613\t77\t/home/me/crowmark/web/crow-1/trees/cm-cd34\n700\t1\t/home/me/crowmark/web/crow-1/webapp\n701\t\t\n";

    #[test]
    fn parses_a_sample() {
        let s = parse_sample(OUT);
        // 30+5+15 busy of 100 ticks (idle 45 + iowait 5).
        assert_eq!(s.cpu_pct, Some(50.0));
        assert_eq!(s.mem_total_gb, Some(3.84));
        assert_eq!(s.mem_used_gb, Some(1.0), "total − available");
        assert_eq!(s.ours, vec![412, 77]);
        assert_eq!(s.claude_total(), 5);
        let ext: Vec<u32> = s.not_ours().iter().map(|p| p.pid).collect();
        assert_eq!(ext, vec![700, 701], "pidfile pids and their children are ours");
        assert_eq!(s.procs[4], Proc { pid: 701, ppid: None, cwd: None });
    }

    #[test]
    fn garbled_or_missing_parts_are_none() {
        assert_eq!(parse_sample(""), Sample::default());
        let s = parse_sample("@stat\ncpu  1 2 3 4\n@mem\nMemTotal: x kB\n@procs\nnot-a-pid\tx\ty\n");
        assert_eq!((s.cpu_pct, s.mem_total_gb, s.mem_used_gb, s.procs.len()), (None, None, None, 0));
        // An older kernel without MemAvailable: MemFree.
        let s = parse_sample("@mem\nMemTotal: 2097152 kB\nMemFree: 1048576 kB\n");
        assert_eq!((s.mem_total_gb, s.mem_used_gb), (Some(2.0), Some(1.0)));
        assert_eq!(cpu_pct("cpu 1 1 1 1", "cpu 1 1 1 1"), Some(0.0), "no ticks between: idle");
        assert_eq!(cpu_pct("cpu 9 9 9 9", "cpu 1 1 1 1"), None, "counters went back (reboot)");
        assert_eq!(cpu_pct("cpu0 1 1 1 1", "cpu0 2 2 2 2"), None, "only the all-CPU line");
        assert_eq!(cpu_pct("cpu 0 0 0 0", "cpu 100 0 0 0"), Some(100.0));
    }

    /// Old pidfiles of dead processes go; a live one's and a new one stay.
    #[cfg(target_os = "linux")]
    #[test]
    fn sampling_clears_dead_pidfiles() {
        let f = |n: &str| std::path::PathBuf::from(format!("/tmp/crowmark-run-sweeptest-{}-{n}.pid", std::process::id()));
        let (dead, live, new, empty) = (f("dead"), f("live"), f("new"), f("empty"));
        let gone = { let mut c = std::process::Command::new("true").spawn().unwrap(); let p = c.id(); c.wait().unwrap(); p };
        std::fs::write(&dead, format!("{gone}\n")).unwrap();
        std::fs::write(&live, format!("{}\n", std::process::id())).unwrap();
        std::fs::write(&new, format!("{gone}\n")).unwrap();
        std::fs::write(&empty, "").unwrap();
        for p in [&dead, &live] {
            assert!(std::process::Command::new("touch").args(["-d", "1 hour ago"]).arg(p).status().unwrap().success());
        }
        let o = std::process::Command::new("bash").arg("-c").arg(SAMPLE_SCRIPT).output().unwrap();
        assert!(o.status.success());
        let left = (dead.exists(), live.exists(), new.exists(), empty.exists());
        for p in [&dead, &live, &new, &empty] { let _ = std::fs::remove_file(p); }
        assert_eq!(left, (false, true, true, true));
        assert!(parse_sample(&String::from_utf8_lossy(&o.stdout)).ours.contains(&std::process::id()));
    }

    #[test]
    fn the_real_script_reads_this_machine() {
        // Linux only: the same commands a sandbox runs.
        if !std::path::Path::new("/proc/stat").exists() {
            return;
        }
        let o = std::process::Command::new("bash").arg("-c").arg(SAMPLE_SCRIPT).output().unwrap();
        assert!(o.status.success());
        let s = parse_sample(&String::from_utf8_lossy(&o.stdout));
        assert!(s.cpu_pct.is_some_and(|c| (0.0..=100.0).contains(&c)), "{s:?}");
        assert!(s.mem_total_gb.unwrap() > 0.0 && s.mem_used_gb.unwrap() <= s.mem_total_gb.unwrap(), "{s:?}");
        assert!(SAMPLE_SCRIPT.starts_with(SAMPLE_MARK));
    }

    #[test]
    fn folder_names() {
        assert_eq!(folder_name("/p/web/crow-1/trees/cm-ab12", 1), "cm-ab12");
        assert_eq!(folder_name("/p/web/crow-1/trees/cm-ab12/src/x", 1), "cm-ab12");
        assert_eq!(folder_name("/p/web/crow-1/webapp/src", 1), "webapp");
        assert_eq!(folder_name("/p/web/crow-1", 1), ".");
        assert_eq!(folder_name("/p/web/crow-12/webapp", 1), "/p/web/crow-12/webapp", "another crow's folder isn't this one's");
        assert_eq!(folder_name("/home/agent", 1), "/home/agent");
    }

    #[test]
    fn capacity_follows_admission() {
        let m = crate::config::Memory::default(); // 4 GB: four sessions by memory, five by the cap
        assert_eq!(capacity(&m), 4);
        let m = crate::config::Memory { total_gb: 64.0, base_gb: 0.0, per_session_gb: 0.1, limit_gb: 60.0, max_sessions: 2 };
        assert_eq!(capacity(&m), 2);
    }

    #[test]
    fn grow_decisions() {
        let full = GrowCheck { max_sandboxes: 2, existing: vec![1], all_full: true, ..Default::default() };
        assert_eq!(grow(&full), Some(2));
        assert_eq!(grow(&GrowCheck { max_sandboxes: 1, ..full.clone() }), None, "default: one sandbox, as before");
        assert_eq!(grow(&GrowCheck { existing: vec![1, 2], ..full.clone() }), None, "at max");
        assert_eq!(grow(&GrowCheck { all_full: false, ..full.clone() }), None, "someone has room");
        assert_eq!(grow(&GrowCheck { held: true, ..full.clone() }), None, "you stopped the sandboxes");
        assert_eq!(grow(&GrowCheck { paused: true, ..full.clone() }), None, "dispatch paused");
        assert_eq!(grow(&GrowCheck { in_flight: true, ..full.clone() }), None, "one at a time");
        assert_eq!(grow(&GrowCheck { backing_off: true, ..full.clone() }), None);
        assert_eq!(grow(&GrowCheck { listing_unsure: true, ..full.clone() }), None);
        assert_eq!(grow(&GrowCheck { existing: vec![], ..full.clone() }), None, "no agent 1: nothing to copy");
        // Gaps are filled first.
        assert_eq!(grow(&GrowCheck { max_sandboxes: 4, existing: vec![1, 3], ..full.clone() }), Some(2));
        assert_eq!(next_agent(&[1, 2, 3], 8), Some(4));
        assert_eq!(next_agent(&[1, 2, 3], 3), None);
    }

    #[test]
    fn idle_decisions() {
        assert!(!idle_stoppable(1, true, 8), "agent 1 is never stopped for idleness");
        assert!(idle_stoppable(2, true, 1), "one Crowmark made");
        assert!(idle_stoppable(2, false, 2), "a crow that may grow");
        assert!(!idle_stoppable(2, false, 1), "your own extra sandbox, in a crow that doesn't grow");
        assert!(is_idle(0, Some(0)));
        assert!(!is_idle(1, Some(0)) && !is_idle(0, Some(1)), "a session of ours, or one you opened");
        assert!(!is_idle(0, None), "not sampled yet");
    }
}
