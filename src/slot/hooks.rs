//! Hooks: scripts in the project folder's `hooks/<phase>/`, run in filename
//! order with `CROW_*` variables set (and the same values as `SLOT_*`, so
//! hooks imported from the slot tool keep working). Safe mode strips the
//! environment to an allowlist — no SSH agent, cloud credentials, git tokens
//! or Docker access reach a hook.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::config::SlotConfig;
use super::paths::{hooks_dir, HOOK_PHASES};
use super::ui;

const SAFE_PASSTHROUGH: &[&str] = &["HOME", "USER", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TZ", "TMPDIR"];
pub const SAFE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Hook files for a phase, sorted. Names starting with `.` or `_` are disabled.
pub fn discover(root: &Path, phase: &str) -> Result<Vec<PathBuf>, String> {
    if !HOOK_PHASES.contains(&phase) {
        return Err(format!("unknown hook phase: {phase:?}"));
    }
    let Ok(rd) = std::fs::read_dir(hooks_dir(root, Some(phase))) else { return Ok(vec![]) };
    let mut v: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file())
        .filter(|p| !p.file_name().and_then(|n| n.to_str()).map(|n| n.starts_with('.') || n.starts_with('_')).unwrap_or(true))
        .collect();
    v.sort();
    Ok(v)
}

/// KEY=VALUE lines, `export` allowed, symmetric quotes stripped, # comments.
pub fn parse_env_file(p: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(text) = std::fs::read(p) else { return out };
    for raw in String::from_utf8_lossy(&text).lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(r) = line.strip_prefix("export ") {
            line = r;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let (k, mut v) = (k.trim(), v.trim());
        if v.len() >= 2 && (v.starts_with('"') && v.ends_with('"') || v.starts_with('\'') && v.ends_with('\'')) {
            v = &v[1..v.len() - 1];
        }
        if !k.is_empty() {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

/// The hook environment: safe mode = allowlist only; default = everything.
/// `.env.agents` values layer on top; CROW_* (and SLOT_*) always win.
pub fn build_env(safe: bool, extra: &BTreeMap<String, String>, file_values: &BTreeMap<String, String>, base: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if safe {
        env.insert("PATH".to_string(), SAFE_PATH.to_string());
        for k in SAFE_PASSTHROUGH {
            if let Some(v) = base.get(*k) {
                env.insert(k.to_string(), v.clone());
            }
        }
    } else {
        env.extend(base.clone());
    }
    env.extend(file_values.clone());
    env.extend(extra.clone());
    env
}

pub struct PhaseCtx<'a> {
    pub cfg: &'a SlotConfig,
    pub crow: u32,
    pub crow_dir: &'a Path,
    pub sandbox: Option<&'a str>,
    pub env_file: Option<&'a Path>,
    pub skills_allowlist: Option<String>,
}

/// The variables a hook gets: each `CROW_X`, and the same value as `SLOT_X`
/// (what hooks written for the slot tool read).
pub fn hook_vars(root: &Path, phase: &str, ctx: &PhaseCtx) -> BTreeMap<String, String> {
    let mut vars = vec![("ROOT", root.display().to_string()), ("NUM", ctx.crow.to_string()), ("DIR", ctx.crow_dir.display().to_string()),
                        ("PREFIX", ctx.cfg.prefix.clone()), ("MODE", ctx.cfg.mode.clone()), ("PHASE", phase.to_string())];
    if let Some(s) = ctx.sandbox {
        vars.push(("SANDBOX", s.into()));
    }
    if let Some(a) = &ctx.skills_allowlist {
        vars.push(("SKILLS_ALLOWLIST", a.clone()));
    }
    let mut extra = BTreeMap::new();
    for (k, v) in vars {
        extra.insert(format!("SLOT_{k}"), v.clone());
        extra.insert(format!("CROW_{k}"), v);
    }
    extra
}

pub fn run_phase(root: &Path, phase: &str, ctx: &PhaseCtx) -> Result<(), String> {
    let hooks = discover(root, phase)?;
    if hooks.is_empty() {
        ui::info(&format!("no hooks in {phase}/"));
        return Ok(());
    }
    ui::step(&format!("Running {phase} hooks ({})", hooks.len()));
    let extra = hook_vars(root, phase, ctx);
    let file_values = ctx.env_file.filter(|p| p.is_file()).map(parse_env_file).unwrap_or_default();
    let base: BTreeMap<String, String> = std::env::vars().collect();
    let env = build_env(false, &extra, &file_values, &base);
    for hook in hooks {
        let name = hook.file_name().unwrap().to_string_lossy().to_string();
        let shebang = std::fs::read(&hook).map(|b| b.starts_with(b"#!")).unwrap_or(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&hook).map(|m| m.permissions().mode()).unwrap_or(0);
            if mode & 0o100 == 0 {
                if !shebang {
                    ui::warn(&format!("skipping {name} — no executable bit and no shebang"));
                    continue;
                }
                let _ = std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(mode | 0o111));
            }
        }
        // Windows can't exec a script: hooks there run with bash (Git for
        // Windows has it), so like Unix they need a shebang line.
        if !cfg!(unix) && !shebang {
            ui::warn(&format!("skipping {name} — no shebang"));
            continue;
        }
        ui::info(&format!("→ {name}"));
        let mut cmd = if cfg!(unix) { Command::new(&hook) } else { let mut c = Command::new("bash"); c.arg(&hook); c };
        let st = cmd.current_dir(root).env_clear().envs(&env).status().map_err(|e| format!("hook {phase}/{name}: {e}"))?;
        if !st.success() {
            return Err(format!("hook failed: {phase}/{name} (exit {})", st.code().unwrap_or(-1)));
        }
    }
    ui::ok(&format!("{phase} hooks complete"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn env_rules() {
        let base = m(&[("PATH", "/home/me/bin"), ("HOME", "/h"), ("AWS_SECRET_ACCESS_KEY", "s"), ("SSH_AUTH_SOCK", "/s"), ("GITHUB_TOKEN", "g")]);
        let extra = m(&[("CROW_NUM", "1")]);
        let file = m(&[("API_KEY", "redacted"), ("CROW_NUM", "99")]);
        let safe = build_env(true, &extra, &file, &base);
        assert_eq!(safe, m(&[("PATH", SAFE_PATH), ("HOME", "/h"), ("API_KEY", "redacted"), ("CROW_NUM", "1")]));
        let open = build_env(false, &extra, &file, &base);
        assert_eq!(open["GITHUB_TOKEN"], "g");
        assert_eq!(open["CROW_NUM"], "1");
    }

    #[test]
    fn crow_and_slot_variables() {
        let cfg = SlotConfig::parse("prefix='x'\nmode='safe'\n[[project]]\npath='/a'").unwrap();
        let (root, dir) = (Path::new("/p/x"), Path::new("/p/x/crow-2"));
        let ctx = PhaseCtx { cfg: &cfg, crow: 2, crow_dir: dir, sandbox: Some("crow-x-2-1"), env_file: None, skills_allowlist: Some("a,b".into()) };
        let v = hook_vars(root, "post-setup", &ctx);
        let names = ["ROOT", "NUM", "DIR", "PREFIX", "MODE", "PHASE", "SANDBOX", "SKILLS_ALLOWLIST"];
        assert_eq!(v.len(), names.len() * 2, "{v:?}");
        for n in names {
            assert_eq!(v[&format!("CROW_{n}")], v[&format!("SLOT_{n}")], "{n}");
        }
        assert_eq!((v["CROW_NUM"].as_str(), v["SLOT_SANDBOX"].as_str(), v["CROW_MODE"].as_str()), ("2", "crow-x-2-1", "safe"));
        let ctx = PhaseCtx { sandbox: None, skills_allowlist: None, ..ctx };
        assert!(!hook_vars(root, "post-clone", &ctx).contains_key("SLOT_SANDBOX"), "no sandbox yet: neither name");
    }

    #[test]
    fn env_file_parsing() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".env.agents");
        std::fs::write(&p, "# c\nA=1\nexport B=\"two words\"\nC='x'\nD=\"unbalanced'\nnoequals\n =v\nE=a=b\n").unwrap();
        assert_eq!(parse_env_file(&p), m(&[("A", "1"), ("B", "two words"), ("C", "x"), ("D", "\"unbalanced'"), ("E", "a=b")]));
        assert!(parse_env_file(&d.path().join("none")).is_empty());
    }

    #[test]
    fn runs_in_order_with_env_and_fails_loudly() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let ph = hooks_dir(root, Some("post-clone"));
        std::fs::create_dir_all(&ph).unwrap();
        let out = root.join("out.txt");
        // Quoted, and with / so Git Bash on Windows reads it as a path too.
        let o = format!("'{}'", out.display().to_string().replace('\\', "/"));
        std::fs::write(ph.join("02-b.sh"), format!("#!/bin/sh\necho \"b $CROW_NUM $CROW_PHASE $SLOT_NUM ${{AWS_X:-none}} $K\" >> {o}\n")).unwrap();
        std::fs::write(ph.join("01-a.sh"), format!("#!/bin/sh\necho a >> {o}\n")).unwrap();
        std::fs::write(ph.join("_off.sh"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(ph.join("03-noshebang"), "exit 1\n").unwrap();
        std::fs::write(root.join(".env.agents"), "K=fromfile\n").unwrap();
        let cfg = SlotConfig::parse("prefix='x'\n[[project]]\npath='/a'").unwrap();
        let ctx = PhaseCtx { cfg: &cfg, crow: 3, crow_dir: root, sandbox: None, env_file: Some(&root.join(".env.agents")), skills_allowlist: None };
        std::env::set_var("AWS_X", "leak");
        run_phase(root, "post-clone", &ctx).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "a\nb 3 post-clone 3 leak fromfile\n");
        std::fs::write(ph.join("04-fail.sh"), "#!/bin/sh\nexit 7\n").unwrap();
        assert!(run_phase(root, "post-clone", &ctx).unwrap_err().contains("04-fail.sh (exit 7)"));
        assert!(discover(root, "nope").is_err());
        assert!(discover(root, "sync").unwrap().is_empty());
    }
}
