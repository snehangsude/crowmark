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
use crate::slot::ops::{self, Problem};
use crate::slot::paths::{self, hooks_dir, CONFIG_FILENAME, SLOT_CONFIG_FILENAME};
use crate::slot::sbx;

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
        // The name becomes a folder in the crow (`crow-1/<name>`): one
        // folder's name, so the clone can't land anywhere else.
        if !valid_project_name(&p.name) {
            return Err(format!("{}: project name {:?} can't be used (it names the clone's folder: letters, digits, - _ . only, up to 60, not starting with a dot)",
                src.join(SLOT_CONFIG_FILENAME).display(), p.name));
        }
        p.path = absolute(&src, &p.path);
        for s in &mut p.secrets {
            s.host = absolute(&src, &s.host);
        }
    }
    Ok((src, cfg))
}

/// A project name that is one folder's name: no separators, no `..`.
pub fn valid_project_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 60 && !n.starts_with('.') && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// What an import of a slot folder will make: its sandbox.toml with only the
/// projects that can be cloned, the ones left out (and why), and warnings
/// (secret files that are missing: skipped, as for any crow).
pub struct Plan {
    pub cfg: SlotConfig,
    pub skipped: Vec<Problem>,
    pub warnings: Vec<String>,
}

/// Check every project of the slot folder `src` before anything is made.
/// Err (with every problem) if none of them can be cloned.
pub fn plan(src: &Path, cfg: SlotConfig) -> Result<Plan, String> {
    let (good, skipped, warnings) = ops::check_projects(src, &cfg.projects);
    if good.is_empty() {
        let file = src.join(SLOT_CONFIG_FILENAME);
        return Err(format!("nothing imported: none of the {} project(s) in {} can be cloned:\n{}\nFix the path(s) in {}, then import again.",
            skipped.len(), file.display(), ops::problem_list(&skipped), file.display()));
    }
    Ok(Plan { cfg: SlotConfig { projects: good, ..cfg }, skipped, warnings })
}

/// How to bring a skipped project in later.
pub fn fix_hint(p: &Problem, src: &Path, workspace: &str) -> String {
    format!("put the repo back at {} (or fix its path in {}), then add it: crowmark add <repo> --to {workspace} (or Add project → Repo into a workspace)",
        p.path.display(), src.join(SLOT_CONFIG_FILENAME).display())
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

/// Remove what an earlier, unfinished import of `src` left at `root` (the
/// caller has checked no workspace uses it), so the import can start over.
/// Only a folder this import made: its crow.toml starts with the marker for
/// `src`. Refused if a crow there holds card worktrees (work isn't thrown
/// away). The crow's sandbox goes too, if sbx says it's this folder's.
pub fn clear_leftover(root: &Path, src: &Path, log: &mut dyn FnMut(String)) -> Result<(), String> {
    if !is_same_import(root, src) {
        return Err(format!("{} already exists and isn't an unfinished import of {}: not touching it", root.display(), src.display()));
    }
    let crows = paths::crows(root);
    for n in &crows {
        let trees = paths::trees_dir(root, *n);
        if std::fs::read_dir(&trees).map(|mut d| d.next().is_some()).unwrap_or(false) {
            return Err(format!("{} looks like an earlier import of {}, but {} holds card worktrees: not touching it. Move it away (or remove it), then import again.",
                root.display(), src.display(), trees.display()));
        }
    }
    if let Ok(cfg) = SlotConfig::load(root) {
        let listed = sbx::list_checked()?;
        for n in &crows {
            let name = paths::sandbox_name(&cfg.prefix, *n, 1);
            let ours = listed.iter().any(|s| s.get("sandbox") == Some(&name)
                && s.get("workspace").map(|w| resolved(Path::new(w)) == resolved(&paths::crow_dir(root, *n))).unwrap_or(false));
            if ours {
                sbx::remove(&name).map_err(|e| format!("remove the sandbox {name} an earlier import left: {e}"))?;
                log(format!("removed sandbox {name} (left by an earlier, unfinished import)"));
            }
        }
    }
    std::fs::remove_dir_all(root).map_err(|e| format!("remove {}: {e}", root.display()))?;
    log(format!("removed {} (an earlier, unfinished import of {})", root.display(), src.display()));
    Ok(())
}

/// Make the project folder `root`: crow.toml (from the slot folder's
/// sandbox.toml, without the `skipped` projects: they're listed in a comment),
/// a copy of its hooks and of its `.env.agents`. Nothing is written in `src`.
pub fn write_project(root: &Path, src: &Path, cfg: &SlotConfig, skipped: &[Problem], log: &mut dyn FnMut(String)) -> Result<(), String> {
    if inside(root, src) {
        return Err(format!("{} is inside the slot folder {}: set another projects folder (CROWMARK_PROJECTS)", root.display(), src.display()));
    }
    std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let file = root.join(CONFIG_FILENAME);
    let mut text = format!("{}\n", marker(src));
    if !skipped.is_empty() {
        text.push_str(&format!("# Left out (they couldn't be cloned); add each later with `crowmark add <repo> --to <workspace>`:\n"));
        for p in skipped {
            text.push_str(&format!("#   {}: {}\n", p.name, p.reason.replace('\n', " ")));
        }
    }
    text.push_str(&cfg.render());
    std::fs::write(&file, text).map_err(|e| format!("{}: {e}", file.display()))?;
    log(format!("wrote {} from {}", file.display(), src.join(SLOT_CONFIG_FILENAME).display()));
    let (from, to) = (hooks_dir(src, None), hooks_dir(root, None));
    if std::fs::symlink_metadata(&from).map(|m| m.is_dir()).unwrap_or(false) && !to.exists() {
        copy_tree(&from, &to, log)?;
        log(format!("copied hooks {} → {}", from.display(), to.display()));
    }
    // The redacted values (hooks read them; secrets may list it). Private to you, like the secrets.
    let (from, to) = (src.join(DEFAULT_REDACTED_ENV), root.join(DEFAULT_REDACTED_ENV));
    // (The file itself: a link there could name any file of yours, and its
    // content would be handed to hooks and agents.)
    let plain = std::fs::symlink_metadata(&from).map(|m| m.is_file()).unwrap_or(false);
    if !plain && std::fs::symlink_metadata(&from).is_ok() {
        log(format!("skipped {} (a link, not a file)", from.display()));
    }
    if plain && std::fs::symlink_metadata(&to).is_err() {
        let bytes = std::fs::read(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        crate::private::write(&to, &bytes)?;
        log(format!("copied {} → {}", from.display(), to.display()));
    }
    Ok(())
}

/// Copy a folder: its files and folders. Symlinks are skipped (and said),
/// whatever they point at: the copy holds only what is in the folder, never
/// the content of a file somewhere else that a link in it names.
fn copy_tree(from: &Path, to: &Path, log: &mut dyn FnMut(String)) -> Result<(), String> {
    std::fs::create_dir(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let mut entries: Vec<_> = std::fs::read_dir(from).map_err(|e| format!("{}: {e}", from.display()))?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let (path, dest) = (e.path(), to.join(e.file_name()));
        let ft = e.file_type().map_err(|e| format!("{}: {e}", path.display()))?;
        if ft.is_dir() {
            copy_tree(&path, &dest, log)?;
        } else if ft.is_file() {
            std::fs::copy(&path, &dest).map_err(|e| format!("copy {}: {e}", path.display()))?;
        } else {
            log(format!("skipped {} ({})", path.display(), if ft.is_symlink() { "a link" } else { "not a file or folder" }));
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
    fn broken_projects_are_left_out_and_said() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("repos/web");
        std::fs::create_dir_all(&host).unwrap();
        testutil::repo(&host);
        testutil::commit(&host, "a.txt", "1", "one");
        std::fs::create_dir_all(d.path().join("repos/notes")).unwrap();
        let slot = d.path().join("slot");
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(slot.join("sandbox.toml"), "prefix = 'p'\n\
            [[project]]\npath = '../repos/web'\n[[project.secrets]]\nhost = 'missing.env'\nslot = '.env'\n\
            [[project]]\npath = '../repos/superhealth'\n\
            [[project]]\npath = '../repos/notes'\n").unwrap();
        let before = tree_hash(&slot);
        let (src, cfg) = read_source(&slot).unwrap();
        let pl = plan(&src, cfg).unwrap();
        assert_eq!(pl.cfg.projects.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["web"]);
        assert_eq!(pl.skipped.iter().map(|p| (p.name.as_str(), p.reason.contains("doesn't exist"), p.reason.contains("isn't a git repository"))).collect::<Vec<_>>(),
            [("superhealth", true, false), ("notes", false, true)]);
        assert_eq!(pl.warnings, vec![format!("web: secret file missing, skipped: {}", src.join("missing.env").display())]);
        assert!(fix_hint(&pl.skipped[0], &src, "p").contains("crowmark add <repo> --to p"));
        let root = d.path().join("projects/p");
        write_project(&root, &src, &pl.cfg, &pl.skipped, &mut |_| {}).unwrap();
        assert!(is_same_import(&root, &src), "the marker stays the first line");
        let text = std::fs::read_to_string(root.join(CONFIG_FILENAME)).unwrap();
        assert!(text.contains("#   superhealth: ") && text.contains("#   notes: "), "{text}");
        assert_eq!(SlotConfig::load(&root).unwrap().projects, pl.cfg.projects, "only the ones that clone");

        // All broken: refused with every problem, nothing made.
        let only_bad = d.path().join("bad slot");
        std::fs::create_dir_all(&only_bad).unwrap();
        std::fs::write(only_bad.join("sandbox.toml"), "prefix = 'b'\n[[project]]\npath = '/nonexistent/a'\n[[project]]\npath = '../repos/notes'\n").unwrap();
        let (src2, cfg2) = read_source(&only_bad).unwrap();
        let e = plan(&src2, cfg2).err().unwrap();
        assert!(e.starts_with("nothing imported") && e.contains("· a: ") && e.contains("· notes: ") && e.contains("sandbox.toml"), "{e}");
        assert_eq!(tree_hash(&slot), before, "the slot folder is unchanged");
    }

    #[test]
    fn leftover_of_an_unfinished_import() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("slot");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("sandbox.toml"), "prefix = 'p'\n[[project]]\npath = '/x'\n").unwrap();
        let before = tree_hash(&src);
        let cfg = SlotConfig::parse("prefix = 'p'\n[[project]]\npath = '/x'\n").unwrap();
        // Not made by this import: never touched.
        let mine = d.path().join("projects/mine");
        std::fs::create_dir_all(&mine).unwrap();
        std::fs::write(mine.join("notes.txt"), "keep").unwrap();
        assert!(clear_leftover(&mine, &src, &mut |_| {}).unwrap_err().contains("not touching it"));
        assert!(mine.join("notes.txt").exists());
        let other = d.path().join("projects/other");
        let elsewhere = d.path().join("another slot");
        std::fs::create_dir_all(&elsewhere).unwrap();
        write_project(&other, &elsewhere, &cfg, &[], &mut |_| {}).unwrap();
        assert!(clear_leftover(&other, &src, &mut |_| {}).is_err(), "an import of another folder");
        assert!(other.join(CONFIG_FILENAME).exists());
        // Made by it, with card worktrees: refused, kept.
        let root = d.path().join("projects/p");
        write_project(&root, &src, &cfg, &[], &mut |_| {}).unwrap();
        std::fs::create_dir_all(paths::worktree_dir(&root, 1, "card-1")).unwrap();
        assert!(clear_leftover(&root, &src, &mut |_| {}).unwrap_err().contains("card worktrees"));
        assert!(root.join(CONFIG_FILENAME).exists());
        // Made by it, half done (a clone, files a hook wrote): removed.
        std::fs::remove_dir_all(paths::trees_dir(&root, 1)).unwrap();
        std::fs::create_dir_all(paths::crow_dir(&root, 1).join("web/.git")).unwrap();
        std::fs::write(root.join("hooked"), "x").unwrap();
        let mut log = Vec::new();
        clear_leftover(&root, &src, &mut |l| log.push(l)).unwrap();
        assert!(!root.exists() && log.iter().any(|l| l.contains("unfinished import")), "{log:?}");
        assert_eq!(tree_hash(&src), before);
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
        write_project(&root, &src, &cfg, &[], &mut |l| log.push(l)).unwrap();
        assert!(is_same_import(&root, &src) && !is_same_import(&root, d.path()));
        let back = SlotConfig::load(&root).unwrap();
        assert_eq!(back.projects, cfg.projects, "crow.toml holds the absolute paths");
        assert!(root.join("hooks/post-clone/01-mark.sh").is_file() && root.join("hooks/post-clone/lib/x.sh").is_file());
        assert!(std::fs::symlink_metadata(root.join("hooks/post-clone/_linked.sh")).is_err(), "a link, even to a file in the folder, isn't copied");
        assert!(log.iter().any(|l| l.contains("_linked.sh") && l.contains("a link")), "{log:?}");
        assert!(!root.join("hooks/post-clone/lib/root").exists(), "a link to a folder isn't followed");
        assert_eq!(std::fs::read_to_string(root.join(".env.agents")).unwrap(), "K=v\n", "the redacted values come along");
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(root.join(".env.agents")).unwrap().permissions().mode() & 0o777, 0o600, "private to you");
        }
        let toml = std::fs::read_to_string(root.join(CONFIG_FILENAME)).unwrap();
        assert!(toml.contains("clone = \".env\"") && !toml.contains("slot ="), "written with Crowmark's key: {toml}");
        // A slot folder whose .env.agents is a link to another file of
        // yours: not read. A project named to land outside the crow: refused.
        let tricky = d.path().join("tricky");
        std::fs::create_dir_all(&tricky).unwrap();
        std::fs::write(d.path().join("id_rsa"), "PRIVATE KEY\n").unwrap();
        std::os::unix::fs::symlink(d.path().join("id_rsa"), tricky.join(".env.agents")).unwrap();
        std::fs::write(tricky.join("sandbox.toml"), format!("prefix = 't'\n[[project]]\npath = '{}'\n", host.display())).unwrap();
        let (tsrc, tcfg) = read_source(&tricky).unwrap();
        let troot = d.path().join("projects/t");
        let mut tlog = Vec::new();
        write_project(&troot, &tsrc, &tcfg, &[], &mut |l| tlog.push(l)).unwrap();
        assert!(std::fs::symlink_metadata(troot.join(".env.agents")).is_err() && tlog.iter().any(|l| l.contains(".env.agents") && l.contains("a link")), "{tlog:?}");
        for name in ["../../escaped", "a/b", "..", ".hidden", "a\\b", "x y", ""] {
            std::fs::write(tricky.join("sandbox.toml"), format!("prefix = 't'\n[[project]]\npath = '{}'\nname = {}\n", host.display(), toml::Value::String(name.into()))).unwrap();
            if name.is_empty() {
                assert!(read_source(&tricky).is_ok(), "no name: the repo folder's");
            } else {
                let e = read_source(&tricky).unwrap_err();
                assert!(e.contains("can't be used"), "{name:?}: {e}");
            }
        }
        assert!(valid_project_name("web-app_2.0") && !valid_project_name("../x") && !valid_project_name("a/b"));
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
        assert!(write_project(&slot.join("projects/x"), &src, &cfg, &[], &mut |_| {}).unwrap_err().contains("inside the slot folder"));
        assert!(write_project(&slot, &src, &cfg, &[], &mut |_| {}).is_err());
        assert_eq!(tree_hash(&slot), before);
        assert!(read_source(d.path()).unwrap_err().contains("no sandbox.toml"));
    }
}
