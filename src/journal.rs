//! Append-only journal. Every decision the daemon makes is a line here first;
//! the in-memory state is just a replay of it, so a restart picks up exactly
//! where it left off and there's a full record of who did what.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub seq: u64,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub kind: String,
    /// Who caused it: "crowmark", "you", "master", "cli", or a named API client.
    pub actor: String,
    #[serde(default)]
    pub data: Value,
}

pub struct Journal {
    path: PathBuf,
    inner: Mutex<Inner>,
}

struct Inner {
    file: File,
    entries: Vec<Entry>,
}

impl Journal {
    /// Open (or create) the journal and return it with everything already in it.
    /// A torn last line (crash mid-write) is dropped and truncated away.
    pub fn open(path: &Path) -> Result<Journal, String> {
        let mut entries = Vec::new();
        let mut good_len: u64 = 0;
        if path.exists() {
            let f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let mut reader = BufReader::new(f);
            let mut line = String::new();
            loop {
                line.clear();
                let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                if !line.ends_with('\n') {
                    break; // torn write
                }
                match serde_json::from_str::<Entry>(&line) {
                    Ok(e) => {
                        entries.push(e);
                        good_len += n as u64;
                    }
                    Err(_) => break,
                }
            }
        }
        // Cut a torn tail first, with a handle that may write anywhere: Windows
        // refuses to truncate through an append-only handle.
        if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) > good_len {
            let f = OpenOptions::new().write(true).open(path).map_err(|e| format!("{}: {e}", path.display()))?;
            f.set_len(good_len).map_err(|e| format!("{}: {e}", path.display()))?;
        }
        // Private to you (0600 on Unix): it holds every plan, answer and note.
        let file = crate::private::append(path)?;
        Ok(Journal { path: path.to_path_buf(), inner: Mutex::new(Inner { file, entries }) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn all(&self) -> Vec<Entry> {
        self.inner.lock().unwrap().entries.clone()
    }

    pub fn append(&self, task_id: Option<&str>, kind: &str, actor: &str, data: Value) -> Result<Entry, String> {
        let mut inner = self.inner.lock().unwrap();
        let seq = inner.entries.last().map(|e| e.seq + 1).unwrap_or(1);
        let entry = Entry { seq, at: now_rfc3339(), task_id: task_id.map(str::to_string), kind: kind.into(), actor: actor.into(), data };
        let mut line = serde_json::to_string(&entry).map_err(|e| e.to_string())?;
        line.push('\n');
        inner.file.write_all(line.as_bytes()).map_err(|e| format!("journal write: {e}"))?;
        inner.file.sync_data().map_err(|e| format!("journal sync: {e}"))?;
        inner.entries.push(entry.clone());
        Ok(entry)
    }

    pub fn since(&self, seq: u64, limit: usize) -> Vec<Entry> {
        let inner = self.inner.lock().unwrap();
        let start = inner.entries.partition_point(|e| e.seq <= seq);
        inner.entries[start..].iter().take(limit).cloned().collect()
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.lock().unwrap().entries.last().map(|e| e.seq).unwrap_or(0)
    }
}

pub fn now_rfc3339() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    fmt_unix(d.as_secs() as i64)
}

/// Unix seconds → `YYYY-MM-DDTHH:MM:SSZ` (Howard Hinnant's civil-from-days).
pub fn fmt_unix(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Write a small file atomically (tmp + rename), private to you (0600 on Unix).
pub fn write_atomic(path: &Path, contents: &str) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    crate::private::write(&tmp, contents.as_bytes())?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dates() {
        assert_eq!(fmt_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(fmt_unix(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(fmt_unix(1_798_000_000), "2026-12-23T04:26:40Z");
    }

    #[test]
    fn append_replay_and_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("j.jsonl");
        {
            let j = Journal::open(&p).unwrap();
            j.append(Some("t1"), "task.queued", "plyn:you", json!({"title": "a"})).unwrap();
            j.append(None, "dispatch.paused", "you", json!({})).unwrap();
            assert_eq!(j.last_seq(), 2);
            assert_eq!(j.since(1, 10).len(), 1);
        }
        // Simulate a crash mid-write.
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"seq\":3,\"at\":\"x\",\"ki").unwrap();
        drop(f);
        let j = Journal::open(&p).unwrap();
        assert_eq!(j.all().len(), 2);
        let e = j.append(Some("t1"), "plan.started", "crowmark", json!({})).unwrap();
        assert_eq!(e.seq, 3);
        let j2 = Journal::open(&p).unwrap();
        assert_eq!(j2.all().iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    }
}
