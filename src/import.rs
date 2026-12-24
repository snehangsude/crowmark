//! Import from the `slot` tool: a new Crowmark project folder made from a
//! slot folder's `sandbox.toml`.
//!
//! The slot folder is only ever read. Its sandbox.toml becomes the new
//! project's crow.toml (repo and secret paths made absolute, so they still
//! point where they did), its `hooks/` folder is copied, and so is its root
//! `.env.agents` (the redacted values agents and hooks get). Everything else
//! (clones, worktrees, the slot tool's sandboxes) stays as it is and isn't
//! used: the new project gets its own crow 1, made like a new project's.

use std::path::{Path, PathBuf};

use crate::slot::config::SlotConfig;
use crate::slot::env::DEFAULT_REDACTED_ENV;
use crate::slot::paths::{hooks_dir, CONFIG_FILENAME, SLOT_CONFIG_FILENAME};

/// `…/sandbox.toml` or its folder → the folder.
pub fn slot_folder_of(p: &Path) -> PathBuf {
    if p.file_name().map(|n| n == SLOT_CONFIG_FILENAME).unwrap_or(false) || p.is_file() {
        p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
    } else {
        p.to_path_buf()
    }
}

fn absolute(base: &Path, p: &Path) -> PathBuf {
    let j = if p.is_absolute() { p.to_path_buf() } else { base.join(p) };
    j.canonicalize().unwrap_or(j)
}

/// The slot folder (resolved) and its sandbox.toml, with every repo and
/// secret path made absolute (relative ones were relative to the folder).
pub fn read_source(p: &Path) -> Result<(PathBuf, SlotConfig), String> {
    let src = slot_folder_of(p);
    let src = src.canonicalize().map_err(|e| format!("{}: {e}", src.display()))?;
    if !src.join(SLOT_CONFIG_FILENAME).is_file() {
        return Err(format!("{} has no {SLOT_CONFIG_FILENAME}: give a folder of the slot tool, or its {SLOT_CONFIG_FILENAME}", src.display()));
    }
    let mut cfg = SlotConfig::load_file(&src.join(SLOT_CONFIG_FILENAME))?;
    for p in &mut cfg.projects {
        p.path = absolute(&src, &p.path);
        for s in &mut p.secrets {
            s.host = absolute(&src, &s.host);
        }
    }
    Ok((src, cfg))
}

/// The first line of an imported project's crow.toml.
pub fn marker(src: &Path) -> String {
    format!("# Imported from the slot folder {} (Crowmark only read it).", src.display())
}

/// Was `root` made by importing `src` (and maybe not finished)?
pub fn is_same_import(root: &Path, src: &Path) -> bool {
    std::fs::read_to_string(root.join(CONFIG_FILENAME)).map(|t| t.lines().next() == Some(marker(src).as_str())).unwrap_or(false)
}

/// `p` as it resolves, for the part of it that exists.
fn resolved(p: &Path) -> PathBuf {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let mut rest = Vec::new();
    let mut cur = p.as_path();
    loop {
        if let Ok(c) = cur.canonicalize() {
            return rest.iter().rev().fold(c, |acc: PathBuf, n| acc.join(n));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return p.clone(),
        }
    }
}

/// Would writing `root` write inside the slot folder `src`?
pub fn inside(root: &Path, src: &Path) -> bool {
    resolved(root).starts_with(resolved(src))
}

/// Make the project folder `root`: crow.toml (from the slot folder's
/// sandbox.toml), a copy of its hooks and of its `.env.agents`. Nothing is
/// written in `src`.
pub fn write_project(root: &Path, src: &Path, cfg: &SlotConfig, log: &mut dyn FnMut(String)) -> Result<(), String> {
    if inside(root, src) {
        return Err(format!("{} is inside the slot folder {}: set another projects folder (CROWMARK_PROJECTS)", root.display(), src.display()));
    }
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let file = root.join(CONFIG_FILENAME);
    std::fs::write(&file, format!("{}\n{}", marker(src), cfg.render())).map_err(|e| format!("{}: {e}", file.display()))?;
    log(format!("wrote {} from {}", file.display(), src.join(SLOT_CONFIG_FILENAME).display()));
    let (from, to) = (hooks_dir(src, None), hooks_dir(root, None));
    if std::fs::symlink_metadata(&from).map(|m| m.is_dir()).unwrap_or(false) && !to.exists() {
        copy_tree(&from, &to, log)?;
        log(format!("copied hooks {} → {}", from.display(), to.display()));
    }
    // The redacted values (hooks read them; secrets may list it). Private to you, like the secrets.
    let (from, to) = (src.join(DEFAULT_REDACTED_ENV), root.join(DEFAULT_REDACTED_ENV));
    if from.is_file() && std::fs::symlink_metadata(&to).is_err() {
        let bytes = std::fs::read(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        crate::private::write(&to, &bytes)?;
        log(format!("copied {} → {}", from.display(), to.display()));
    }
    Ok(())
}

/// Copy a folder: files (a symlink to a file: its content), folders. Other
/// symlinks are skipped, so the copy never reaches outside what it reads.
fn copy_tree(from: &Path, to: &Path, log: &mut dyn FnMut(String)) -> Result<(), String> {
    std::fs::create_dir(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let mut entries: Vec<_> = std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let (path, dest) = (e.path(), to.join(e.file_name()));
        let ft = e.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        if ft.is_dir() {
            copy_tree(&path, &dest, log)?;
        } else if ft.is_file() || (ft.is_symlink() && path.is_file()) {
            std::fs::copy(&path, &dest).map_err(|e| format!("copy {}: {e}", path.display()))?;
        } else {
            log(format!("skipped {} (not a file or folder)", path.display()));
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::slot::git::testutil;
    use crate::slot::{hooks, ops, paths};
    use sha2::{Digest, Sha256};

    /// Everything about a folder tree that a write would change: names,
    /// kinds, modes, modification times, contents, symlink targets.
    fn tree_hash(root: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        fn walk(dir: &Path, root: &Path, h: &mut Sha256) {
            let mut v: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
            v.sort_by_key(|e| e.file_name());
            for e in v {
                let p = e.path();
                let m = std::fs::symlink_metadata(&p).unwrap();
                h.update(p.strip_prefix(root).unwrap().to_string_lossy().as_bytes());
                h.update(format!("|{:o}|{:?}|", m.permissions().mode(), m.modified().unwrap()).as_bytes());
                if m.file_type().is_symlink() {
                    h.update(std::fs::read_link(&p).unwrap().to_string_lossy().as_bytes());
                } else if m.is_dir() {
                    h.update(b"dir");
                    walk(&p, root, h);
                } else {
                    h.update(std::fs::read(&p).unwrap());
                }
                h.update(b"\n");
            }
        }
        let mut h = Sha256::new();
        walk(root, root, &mut h);
        hex::encode(h.finalize())
    }

    #[test]
    fn import_never_writes_in_the_slot_folder() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("repos/web");
        std::fs::create_dir_all(&host).unwrap();
        testutil::repo(&host);
        testutil::commit(&host, "a.txt", "1", "one");
        // A slot folder as the slot tool leaves it.
        let slot = d.path().join("my slot");
        std::fs::create_dir_all(slot.join("workspace/slot-1/trees")).unwrap();
        std::fs::create_dir_all(slot.join("hooks/post-clone/lib")).unwrap();
        // The slot tool's key for a secret's place in the clone is `slot`.
        std::fs::write(slot.join("sandbox.toml"), "prefix = 'My App'\nmemory = '6g'\n[[project]]\npath = '../repos/web'\n[[project.secrets]]\nhost = '.env.agents'\nslot = '.env'\n").unwrap();
        std::fs::write(slot.join(".env.agents"), "K=v\n").unwrap();
        // The hook tries to write where it's run and where SLOT_ROOT points.
        std::fs::write(slot.join("hooks/post-clone/01-mark.sh"), "#!/bin/sh\ntouch \"$SLOT_ROOT/hooked-$CROW_NUM\" ran-here\n").unwrap();
        std::fs::write(slot.join("hooks/post-clone/lib/x.sh"), "echo x\n").unwrap();
        std::os::unix::fs::symlink(slot.join("hooks/post-clone/lib/x.sh"), slot.join("hooks/post-clone/_linked.sh")).unwrap();
        std::os::unix::fs::symlink("/", slot.join("hooks/post-clone/lib/root")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(slot.join("hooks/post-clone/01-mark.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let before = tree_hash(&slot);

        let (src, cfg) = read_source(&slot.join("sandbox.toml")).unwrap();
        assert_eq!(src, slot.canonicalize().unwrap());
        assert_eq!(cfg.prefix, "my-app");
        assert_eq!(cfg.projects[0].path, host.canonicalize().unwrap(), "relative to the slot folder, made absolute");
        assert_eq!(cfg.projects[0].secrets[0].host, src.join(".env.agents"));
        let root = d.path().join("projects/my-app");
        let mut log = Vec::new();
        write_project(&root, &src, &cfg, &mut |l| log.push(l)).unwrap();
        assert!(is_same_import(&root, &src) && !is_same_import(&root, d.path()));
        let back = SlotConfig::load(&root).unwrap();
        assert_eq!(back.projects, cfg.projects, "crow.toml holds the absolute paths");
        assert!(root.join("hooks/post-clone/01-mark.sh").is_file() && root.join("hooks/post-clone/lib/x.sh").is_file());
        assert!(root.join("hooks/post-clone/_linked.sh").is_file(), "a link to a file: its content");
        assert!(!root.join("hooks/post-clone/lib/root").exists(), "a link to a folder isn't followed");
        assert_eq!(std::fs::read_to_string(root.join(".env.agents")).unwrap(), "K=v\n", "the redacted values come along");
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(root.join(".env.agents")).unwrap().permissions().mode() & 0o777, 0o600, "private to you");
        }
        let toml = std::fs::read_to_string(root.join(CONFIG_FILENAME)).unwrap();
        assert!(toml.contains("clone = \".env\"") && !toml.contains("slot ="), "written with Crowmark's key: {toml}");
        // Crow 1, as for a new project (the sandbox aside): clone, secrets, hooks.
        ops::clone_project(&root, 1, &back.projects[0], &mut |l| log.push(l)).unwrap();
        assert_eq!(std::fs::read_to_string(paths::crow_dir(&root, 1).join("web/.env")).unwrap(), "K=v\n");
        let sd = paths::crow_dir(&root, 1);
        let ctx = hooks::PhaseCtx { cfg: &back, crow: 1, crow_dir: &sd, sandbox: None, env_file: None, skills_allowlist: None };
        hooks::run_phase(&root, "post-clone", &ctx).unwrap();
        assert!(root.join("hooked-1").exists() && root.join("ran-here").exists(), "hooks run in the new project");

        assert_eq!(tree_hash(&slot), before, "the slot folder is unchanged (its .env.agents included)");
        assert_eq!(std::fs::read_to_string(slot.join(".env.agents")).unwrap(), "K=v\n");
        // A projects folder inside the slot folder is refused before anything is written.
        assert!(write_project(&slot.join("projects/x"), &src, &cfg, &mut |_| {}).unwrap_err().contains("inside the slot folder"));
        assert!(write_project(&slot, &src, &cfg, &mut |_| {}).is_err());
        assert_eq!(tree_hash(&slot), before);
        assert!(read_source(d.path()).unwrap_err().contains("no sandbox.toml"));
    }
}
