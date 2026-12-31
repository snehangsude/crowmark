//! Where things live in a Crowmark project folder. Pure path arithmetic;
//! nothing here touches the filesystem except `find_slot_folder` and `crows`.
//!
//! ```text
//! <root>/                    a project folder (default ~/crowmark/<name>/)
//!   crow.toml
//!   .env.agents              redacted secrets copied into clones
//!   hooks/<phase>/           post-clone, post-setup
//!   runs/<run_id>/           headless transcripts (outside the sandbox)
//!   mirrors/crow-<n>/<project>.git   this machine's copy of crow n's clone (outside the sandbox)
//!   crow-<n>/<project>/      crow n's clone (shared by its agents)
//!   crow-<n>/trees/<ref>/    one worktree per card
//!   crow-<n>/tasks/          shared scratchpad
//! ```
//!
//! Each crow has its own sandboxes, `crow-<prefix>-<n>-<agent>`, which mount
//! `crow-<n>/`.

use std::path::{Path, PathBuf};

pub const CONFIG_FILENAME: &str = "crow.toml";
/// The config file of the `slot` tool's folders, read (never written) on import.
pub const SLOT_CONFIG_FILENAME: &str = "sandbox.toml";
pub const HOOK_PHASES: &[&str] = &["post-clone", "post-setup", "pre-teardown", "sync"];

/// The slot tool's folder `start` is in (a folder with sandbox.toml), if any.
pub fn find_slot_folder(start: &Path) -> Option<PathBuf> {
    let here = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    here.ancestors().find(|c| c.join(SLOT_CONFIG_FILENAME).is_file()).map(Path::to_path_buf)
}

pub fn crow_dir(root: &Path, crow: u32) -> PathBuf { root.join(format!("crow-{crow}")) }
pub fn hooks_dir(root: &Path, phase: Option<&str>) -> PathBuf {
    let b = root.join("hooks");
    match phase { Some(p) => b.join(p), None => b }
}
pub fn tasks_dir(root: &Path, crow: u32) -> PathBuf { crow_dir(root, crow).join("tasks") }
pub fn trees_dir(root: &Path, crow: u32) -> PathBuf { crow_dir(root, crow).join("trees") }
pub fn worktree_dir(root: &Path, crow: u32, r: &str) -> PathBuf { trees_dir(root, crow).join(sanitize_ref(r)) }
pub fn runs_dir(root: &Path) -> PathBuf { root.join("runs") }
/// The bare repo this machine keeps of a crow's clone (see `git::sync_mirror`).
pub fn mirror_dir(root: &Path, crow: u32, project: &str) -> PathBuf { root.join("mirrors").join(format!("crow-{crow}")).join(format!("{}.git", sanitize_ref(project))) }

/// The crows a project folder has (`crow-<n>/` folders), lowest first.
pub fn crows(root: &Path) -> Vec<u32> {
    let mut v: Vec<u32> = std::fs::read_dir(root).into_iter().flatten().flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().to_str()?.strip_prefix("crow-")?.parse().ok())
        .filter(|n| *n > 0)
        .collect();
    v.sort();
    v
}

/// Lowercase alphanumerics and hyphens; space/_/./ become hyphens. Never empty.
pub fn sanitize_prefix(prefix: &str) -> String {
    let mut out = String::new();
    for ch in prefix.to_lowercase().chars() {
        if ch.is_alphanumeric() || ch == '-' {
            out.push(ch);
        } else if matches!(ch, ' ' | '_' | '.' | '/') {
            out.push('-');
        }
    }
    let t = out.trim_matches('-');
    if t.is_empty() { "project".into() } else { t.to_string() }
}

/// A git ref as a folder name: `feature/login` → `feature-login`. Never empty.
pub fn sanitize_ref(r: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in r.chars() {
        let ok = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        let c = if ok { ch } else { '-' };
        if c == '-' {
            if !last_dash { slug.push('-'); }
            last_dash = true;
        } else {
            slug.push(c);
            last_dash = false;
        }
    }
    let t = slug.trim_matches(|c| c == '-' || c == '.');
    if t.is_empty() { "ref".into() } else { t.to_string() }
}

/// The start of every sandbox name of a crow: `crow-my-app-2-`.
pub fn sandbox_prefix(prefix: &str, crow: u32) -> String {
    format!("crow-{}-{crow}-", sanitize_prefix(prefix))
}

/// `my-app`, crow 2, agent 3 → `crow-my-app-2-3`.
pub fn sandbox_name(prefix: &str, crow: u32, agent: u32) -> String {
    format!("{}{agent}", sandbox_prefix(prefix, crow))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(sanitize_prefix("My App_v2.0"), "my-app-v2-0");
        assert_eq!(sanitize_prefix("!!!"), "project");
        assert_eq!(sanitize_prefix("--a--"), "a");
        assert_eq!(sanitize_ref("feature/login"), "feature-login");
        assert_eq!(sanitize_ref("release/v1.2.0"), "release-v1.2.0");
        assert_eq!(sanitize_ref("a//b  c"), "a-b-c");
        assert_eq!(sanitize_ref("..hidden"), "hidden");
        assert_eq!(sanitize_ref("///"), "ref");
        assert_eq!(sandbox_name("My App", 2, 3), "crow-my-app-2-3");
        let r = Path::new("/p");
        assert_eq!(worktree_dir(r, 1, "feat/x"), PathBuf::from("/p/crow-1/trees/feat-x"));
    }

    #[test]
    fn finds_slot_folders_and_crows() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(SLOT_CONFIG_FILENAME), "").unwrap();
        let deep = d.path().join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(find_slot_folder(&deep).unwrap(), d.path().canonicalize().unwrap());
        let other = tempfile::tempdir().unwrap();
        assert!(find_slot_folder(other.path()).is_none());
        for f in ["crow-2", "crow-1", "crow-x", "crow-0", "workspace"] {
            std::fs::create_dir(other.path().join(f)).unwrap();
        }
        std::fs::write(other.path().join("crow-3"), "a file").unwrap();
        assert_eq!(crows(other.path()), [1, 2]);
        assert!(crows(&other.path().join("none")).is_empty());
    }
}
