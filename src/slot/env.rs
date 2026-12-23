//! Secret files listed in sandbox.toml (`[[project.secrets]]`), copied into a
//! slot's clone (0600) when it's created. By convention the host copy is a
//! redacted `.agents` file (`.env.agents`).

use std::path::{Path, PathBuf};

use super::config::{ProjectSpec, Secret};

pub const REDACTED_MARKER: &str = ".agents";
pub const DEFAULT_REDACTED_ENV: &str = ".env.agents";

pub fn is_redacted_path(p: &Path) -> bool {
    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
    !name.is_empty() && (name.ends_with(REDACTED_MARKER) || name.contains(".agents."))
}

pub fn resolve_host_path(s: &Secret, root: &Path) -> PathBuf {
    let p = if s.host.is_absolute() { s.host.clone() } else { root.join(&s.host) };
    p.canonicalize().unwrap_or(p)
}

/// Copy each secret into the clone (0600). `false` = host file missing (soft).
pub fn copy_secrets_to_slot(p: &ProjectSpec, root: &Path, clone: &Path) -> Result<Vec<(Secret, bool)>, String> {
    let mut out = Vec::new();
    for s in &p.secrets {
        let src = resolve_host_path(s, root);
        if !src.is_file() {
            out.push((s.clone(), false));
            continue;
        }
        let dest = clone.join(&s.slot);
        // The clone's files come from the repo: a committed symlink at
        // `.env` must not make us write your secret somewhere else.
        crate::private::no_symlinks(clone, &dest)?;
        if let Some(d) = dest.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            crate::private::no_symlinks(clone, &dest)?;
        }
        let bytes = std::fs::read(&src).map_err(|e| format!("{}: {e}", src.display()))?;
        crate::private::write(&dest, &bytes)?;
        out.push((s.clone(), true));
    }
    Ok(out)
}

pub fn bootstrap_redacted(real: &Path, redacted: &Path) -> Result<(), String> {
    if redacted.exists() {
        return Err(format!("{} already exists — refusing to overwrite", redacted.display()));
    }
    if !real.is_file() {
        return Err(format!("source not found: {}", real.display()));
    }
    if let Some(d) = redacted.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let bytes = std::fs::read(real).map_err(|e| e.to_string())?;
    crate::private::write(redacted, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_marker() {
        for ok in [".env.agents", ".keys/sa-key.agents.json", ".aws/credentials.agents", "config/DB.AGENTS.yml"] {
            assert!(is_redacted_path(Path::new(ok)), "{ok}");
        }
        for bad in [".env", ".keys/sa-key.json", ".agents/key.json", "secret-config.json", "agents"] {
            assert!(!is_redacted_path(Path::new(bad)), "{bad}");
        }
    }

    #[test]
    fn copy_locks_down() {
        let root = tempfile::tempdir().unwrap();
        let clone = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".env.agents"), "K=v\n").unwrap();
        let spec = ProjectSpec { path: "/a".into(), name: "a".into(), branch: None, skills: None, secrets: vec![
            Secret { host: ".env.agents".into(), slot: ".env".into() },
            Secret { host: "missing.agents".into(), slot: "deep/x".into() },
        ] };
        let r = copy_secrets_to_slot(&spec, root.path(), clone.path()).unwrap();
        assert_eq!(r.iter().map(|x| x.1).collect::<Vec<_>>(), vec![true, false]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(clone.path().join(".env")).unwrap().permissions().mode() & 0o777, 0o600);
            // A repo that commits `.env` as a symlink doesn't get your secret written through it.
            let clone2 = tempfile::tempdir().unwrap();
            let victim = root.path().join("victim");
            std::fs::write(&victim, "keep").unwrap();
            std::os::unix::fs::symlink(&victim, clone2.path().join(".env")).unwrap();
            assert!(copy_secrets_to_slot(&spec, root.path(), clone2.path()).unwrap_err().contains("symlink"));
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        }

        let real = root.path().join(".env");
        std::fs::write(&real, "REAL=1").unwrap();
        assert!(bootstrap_redacted(&real, &root.path().join(".env.agents")).unwrap_err().contains("refusing"));
        bootstrap_redacted(&real, &root.path().join("new/.env.agents")).unwrap();
        assert!(bootstrap_redacted(&root.path().join("nope"), &root.path().join("z.agents")).unwrap_err().contains("not found"));
    }
}
