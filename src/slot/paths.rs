//! Where things live in a workspace (formerly slot's `paths.py`). Pure path
//! arithmetic; nothing here touches the filesystem except `find_project_root`.
//!
//! ```text
//! <root>/                    folder with sandbox.toml
//!   sandbox.toml
//!   .env.agents              redacted secrets copied into clones
//!   hooks/<phase>/           post-clone, post-setup
//!   runs/<run_id>/           headless transcripts (outside the sandbox)
//!   workspace/
//!     slot-<n>/<project>/    the slot's clone (shared by the slot's agents)
//!     slot-<n>/trees/<ref>/  one worktree per card
//!     slot-<n>/tasks/        shared scratchpad
//! ```

use std::path::{Path, PathBuf};

pub const CONFIG_FILENAME: &str = "sandbox.toml";
pub const HOOK_PHASES: &[&str] = &["post-clone", "post-setup", "pre-teardown", "sync"];

pub fn find_project_root(start: &Path) -> Result<PathBuf, String> {
    let here = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());
    for c in here.ancestors() {
        if c.join(CONFIG_FILENAME).is_file() {
            return Ok(c.to_path_buf());
        }
    }
    Err(format!("No {CONFIG_FILENAME} found in {} or any parent. Run `crowmark init` to create one.", here.display()))
}

pub fn workspace_dir(root: &Path) -> PathBuf { root.join("workspace") }
pub fn slot_dir(root: &Path, slot: u32) -> PathBuf { workspace_dir(root).join(format!("slot-{slot}")) }
pub fn hooks_dir(root: &Path, phase: Option<&str>) -> PathBuf {
    let b = root.join("hooks");
    match phase { Some(p) => b.join(p), None => b }
}
pub fn tasks_dir(root: &Path, slot: u32) -> PathBuf { slot_dir(root, slot).join("tasks") }
pub fn trees_dir(root: &Path, slot: u32) -> PathBuf { slot_dir(root, slot).join("trees") }
pub fn worktree_dir(root: &Path, slot: u32, r: &str) -> PathBuf { trees_dir(root, slot).join(sanitize_ref(r)) }
pub fn runs_dir(root: &Path) -> PathBuf { root.join("runs") }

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
    if t.is_empty() { "slot".into() } else { t.to_string() }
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

/// `my-app`, slot 2, agent 3 → `my-app-2-3`.
pub fn sandbox_name(prefix: &str, slot: u32, agent: u32) -> String {
    format!("{}-{slot}-{agent}", sanitize_prefix(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(sanitize_prefix("My App_v2.0"), "my-app-v2-0");
        assert_eq!(sanitize_prefix("!!!"), "slot");
        assert_eq!(sanitize_prefix("--a--"), "a");
        assert_eq!(sanitize_ref("feature/login"), "feature-login");
        assert_eq!(sanitize_ref("release/v1.2.0"), "release-v1.2.0");
        assert_eq!(sanitize_ref("a//b  c"), "a-b-c");
        assert_eq!(sanitize_ref("..hidden"), "hidden");
        assert_eq!(sanitize_ref("///"), "ref");
        assert_eq!(sandbox_name("My App", 2, 3), "my-app-2-3");
        let r = Path::new("/p");
        assert_eq!(worktree_dir(r, 1, "feat/x"), PathBuf::from("/p/workspace/slot-1/trees/feat-x"));
    }

    #[test]
    fn finds_root_walking_up() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join(CONFIG_FILENAME), "").unwrap();
        let deep = d.path().join("a/b");
        std::fs::create_dir_all(&deep).unwrap();
        assert_eq!(find_project_root(&deep).unwrap(), d.path().canonicalize().unwrap());
        let other = tempfile::tempdir().unwrap();
        assert!(find_project_root(other.path()).unwrap_err().contains("crowmark init"));
    }
}
