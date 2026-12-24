//! `crow.toml`: a Crowmark project's prefix, mode, memory and repos. The
//! same schema as the slot tool's `sandbox.toml` (which `load_file` reads
//! on import). Written by hand (small predictable subset); every rewrite
//! keeps the previous file as `crow.toml.bak`.

use std::path::{Path, PathBuf};
use toml::Value;

use super::paths::{sanitize_prefix, CONFIG_FILENAME};

pub const MODE_DEFAULT: &str = "default";
pub const MODE_SAFE: &str = "safe";

#[derive(Debug, Clone, PartialEq)]
pub struct Secret {
    /// On the host, relative to the root or absolute.
    pub host: PathBuf,
    /// Where it goes inside the crow's clone; always relative. The TOML key
    /// is `clone`; `slot` (the slot tool's name for it) is read as the same.
    pub dest: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectSpec {
    pub path: PathBuf,
    pub name: String,
    /// None = whatever the host repo has checked out.
    pub branch: Option<String>,
    /// None = copy all host skills; Some([]) = none; Some(list) = only those.
    pub skills: Option<Vec<String>>,
    pub secrets: Vec<Secret>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SlotConfig {
    pub prefix: String,
    pub mode: String,
    pub memory: String,
    pub projects: Vec<ProjectSpec>,
    /// An old `env = "..."` field was translated into a secret.
    pub has_legacy_env: bool,
}

pub fn expand_user(s: &str) -> PathBuf {
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        return crate::config::home_dir().join(rest);
    } else if s == "~" {
        return crate::config::home_dir();
    }
    PathBuf::from(s)
}

fn vstr(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl ProjectSpec {
    pub fn env_secret(&self) -> Option<&Secret> {
        self.secrets.iter().find(|s| {
            let n = s.dest.file_name().and_then(|n| n.to_str()).unwrap_or("");
            n == ".env" || n.starts_with(".env.")
        })
    }

    fn from_value(v: &Value, idx: usize) -> Result<ProjectSpec, String> {
        let t = v.as_table().ok_or_else(|| format!("project[{idx}] must be a table"))?;
        let raw = t.get("path").map(vstr).ok_or_else(|| format!("project[{idx}] is missing required field 'path'"))?;
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(format!("project[{idx}].path is empty"));
        }
        let path = expand_user(raw);
        let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let name = t.get("name").map(vstr).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or(base);
        let branch = t.get("branch").map(vstr).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let skills = match t.get("skills") {
            None => None,
            Some(Value::Array(a)) => Some(a.iter().map(vstr).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()),
            Some(other) => return Err(format!("project[{idx}].skills must be a list of strings (got {})", other.type_str())),
        };
        let mut secrets = Vec::new();
        if let Some(e) = t.get("env").map(vstr).filter(|s| !s.is_empty()) {
            secrets.push(Secret { host: expand_user(&e), dest: PathBuf::from(".env") });
        }
        if let Some(arr) = t.get("secrets").and_then(Value::as_array) {
            for (si, s) in arr.iter().enumerate() {
                let st = s.as_table().ok_or_else(|| format!("project[{idx}].secrets[{si}] must be a table"))?;
                let host = st.get("host").map(vstr).ok_or_else(|| format!("project[{idx}].secrets[{si}] missing 'host' (the file on your machine)"))?;
                // `clone` (the path in the crow's clone); `slot` is the slot tool's name for it.
                let dest = match (st.get("clone").map(vstr), st.get("slot").map(vstr)) {
                    (Some(c), Some(s)) if c.trim() != s.trim() => {
                        return Err(format!("project[{idx}].secrets[{si}] has both 'clone' and 'slot' (an older name for it), and they differ: keep 'clone'"));
                    }
                    (Some(c), _) => c,
                    (None, Some(s)) => s,
                    (None, None) => return Err(format!("project[{idx}].secrets[{si}] missing 'clone' (where the file goes in the clone, e.g. clone = \".env\")")),
                };
                let (host, dest) = (host.trim().to_string(), dest.trim().to_string());
                if host.is_empty() || dest.is_empty() {
                    return Err(format!("project[{idx}].secrets[{si}] has empty path(s)"));
                }
                // Relative to the clone on every OS: no root (`/x`, `\\x`), no drive (`C:x`).
                let rooted = dest.starts_with('/') || dest.starts_with('\\') || dest.as_bytes().get(1) == Some(&b':');
                let dest = PathBuf::from(dest);
                if rooted || dest.is_absolute() {
                    return Err(format!("project[{idx}].secrets[{si}].clone must be a path inside the clone, relative (got {})", dest.display()));
                }
                secrets.push(Secret { host: expand_user(&host), dest });
            }
        }
        Ok(ProjectSpec { path, name, branch, skills, secrets })
    }

    fn to_toml_lines(&self) -> Vec<String> {
        let mut l = vec!["[[project]]".to_string(), format!("path = {}", q(&self.path.display().to_string()))];
        if Some(self.name.as_str()) != self.path.file_name().and_then(|n| n.to_str()) {
            l.push(format!("name = {}", q(&self.name)));
        }
        if let Some(b) = &self.branch {
            l.push(format!("branch = {}", q(b)));
        }
        if let Some(s) = &self.skills {
            l.push(format!("skills = [{}]", s.iter().map(|x| q(x)).collect::<Vec<_>>().join(", ")));
        }
        for s in &self.secrets {
            l.push(String::new());
            l.push("[[project.secrets]]".into());
            l.push(format!("host = {}", q(&s.host.display().to_string())));
            l.push(format!("clone = {}", q(&s.dest.display().to_string())));
        }
        l
    }
}

/// A TOML basic string (escapes quotes and backslashes).
fn q(s: &str) -> String {
    Value::String(s.to_string()).to_string()
}

impl SlotConfig {
    pub fn is_safe(&self) -> bool {
        self.mode == MODE_SAFE
    }

    pub fn project(&self, name: &str) -> Option<&ProjectSpec> {
        self.projects.iter().find(|p| p.name == name)
    }

    /// The project folder's crow.toml.
    pub fn load(root: &Path) -> Result<SlotConfig, String> {
        Self::load_file(&root.join(CONFIG_FILENAME))
    }

    /// A config file by path (crow.toml, or a slot folder's sandbox.toml on import). Only reads it.
    pub fn load_file(path: &Path) -> Result<SlotConfig, String> {
        if !path.is_file() {
            return Err(format!("No {} at {}", path.file_name().and_then(|n| n.to_str()).unwrap_or(CONFIG_FILENAME), path.display()));
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| if e.starts_with("Could not parse") { format!("{e} ({})", path.display()) } else { e })
    }

    pub fn parse(text: &str) -> Result<SlotConfig, String> {
        let data: toml::Table = text.parse().map_err(|e| format!("Could not parse the config: {e}"))?;
        let prefix = data.get("prefix").map(vstr).unwrap_or_default().trim().to_string();
        if prefix.is_empty() {
            return Err("'prefix' is required at the top level".into());
        }
        let mode = data.get("mode").map(vstr).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| MODE_DEFAULT.into());
        if mode != MODE_DEFAULT && mode != MODE_SAFE {
            return Err(format!("'mode' must be one of ('default', 'safe'), got {mode:?}"));
        }
        let memory = data.get("memory").map(vstr).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "4g".into());
        let raw = data.get("project").and_then(Value::as_array).cloned().unwrap_or_default();
        if raw.is_empty() {
            return Err("at least one [[project]] entry is required".into());
        }
        let projects = raw.iter().enumerate().map(|(i, p)| ProjectSpec::from_value(p, i)).collect::<Result<Vec<_>, _>>()?;
        let mut seen = std::collections::HashSet::new();
        for p in &projects {
            if !seen.insert(p.name.clone()) {
                return Err(format!("duplicate project name: {:?}", p.name));
            }
        }
        let has_legacy_env = raw.iter().any(|p| p.get("env").map(vstr).map(|s| !s.is_empty()).unwrap_or(false));
        Ok(SlotConfig { prefix: sanitize_prefix(&prefix), mode, memory, projects, has_legacy_env })
    }

    pub fn render(&self) -> String {
        let mut l = vec![
            format!("# Crowmark project config ({CONFIG_FILENAME}), safe to edit by hand."),
            format!("# The previous version is kept as {CONFIG_FILENAME}.bak on every rewrite."),
            String::new(),
            format!("prefix = {}", q(&self.prefix)),
            format!("mode = {}", q(&self.mode)),
            format!("memory = {}", q(&self.memory)),
            String::new(),
        ];
        for p in &self.projects {
            l.extend(p.to_toml_lines());
            l.push(String::new());
        }
        l.join("\n")
    }

    pub fn save(&self, root: &Path) -> Result<(), String> {
        let path = root.join(CONFIG_FILENAME);
        if path.is_file() {
            std::fs::copy(&path, root.join(format!("{CONFIG_FILENAME}.bak"))).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, self.render()).map_err(|e| format!("{}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OK: &str = r#"
prefix = "My App"
mode = "safe"
[[project]]
path = "/repos/web"
branch = "main"
skills = ["a", " ", "b"]
[[project.secrets]]
host = ".env.agents"
clone = ".env"
[[project.secrets]]
host = ".keys/sa.agents.json"
slot = ".keys/sa.json"
[[project]]
path = "/repos/api"
name = "backend"
env = ".env.agents"
"#;

    #[test]
    fn parses_and_roundtrips() {
        let c = SlotConfig::parse(OK).unwrap();
        assert_eq!(c.prefix, "my-app");
        assert!(c.is_safe());
        assert_eq!(c.memory, "4g");
        let web = &c.projects[0];
        assert_eq!((web.name.as_str(), web.branch.as_deref()), ("web", Some("main")));
        assert_eq!(web.skills.as_deref(), Some(&["a".to_string(), "b".to_string()][..]));
        assert_eq!(web.env_secret().unwrap().host, PathBuf::from(".env.agents"));
        let api = c.project("backend").unwrap();
        assert_eq!(api.secrets, vec![Secret { host: ".env.agents".into(), dest: ".env".into() }]);
        assert_eq!(web.secrets[1].dest, PathBuf::from(".keys/sa.json"), "`slot =` (the slot tool's key) reads as `clone =`");
        assert!(c.has_legacy_env);
        // render → parse gives the same model (legacy env becomes an explicit secret).
        let text = c.render();
        assert!(text.contains("clone = \".keys/sa.json\"") && !text.contains("slot ="), "written as `clone =`: {text}");
        let again = SlotConfig::parse(&text).unwrap();
        assert_eq!(again.projects, c.projects);
        assert!(!again.has_legacy_env);
    }

    #[test]
    fn rejects_bad_configs() {
        let bad = |t: &str| SlotConfig::parse(t).unwrap_err();
        assert!(bad("mode = 'safe'").contains("prefix"));
        assert!(bad("prefix = 'x'").contains("[[project]]"));
        assert!(bad("prefix = 'x'\nmode = 'yolo'\n[[project]]\npath='/a'").contains("mode"));
        assert!(bad("prefix = 'x'\n[[project]]\nname='a'").contains("'path'"));
        assert!(bad("prefix = 'x'\n[[project]]\npath='/a'\n[[project]]\npath='/b/a'").contains("duplicate"));
        assert!(bad("prefix = 'x'\n[[project]]\npath='/a'\nskills='all'").contains("skills"));
        assert!(bad("prefix = 'x'\n[[project]]\npath='/a'\n[[project.secrets]]\nhost='h.agents'\nslot='/etc/x'").contains("relative"));
        assert!(bad("prefix = 'x'\n[[project]]\npath='/a'\n[[project.secrets]]\nslot='x'").contains("'host'"));
        assert!(bad("prefix = 'x'\n[[project]]\npath='/a'\n[[project.secrets]]\nhost='h.agents'").contains("missing 'clone'"));
        assert!(bad("prefix = 'x'\n[[project]]\npath='/a'\n[[project.secrets]]\nhost='h.agents'\nclone='.env'\nslot='.env2'").contains("both 'clone' and 'slot'"));
        assert!(SlotConfig::parse("prefix = 'x'\n[[project]]\npath='/a'\n[[project.secrets]]\nhost='h.agents'\nclone='.env'\nslot='.env'").is_ok(), "both, the same: fine");
        for key in ["clone", "slot"] {
            for dest in ["/etc/x", "\\\\x", "C:/x", "C:x"] {
                let t = format!("prefix = 'x'\n[[project]]\npath='/a'\n[[project.secrets]]\nhost='h.agents'\n{key}='{dest}'");
                assert!(bad(&t).contains("relative"), "{key} {dest}");
            }
        }
        assert!(bad("prefix = [").contains("Could not parse"));
    }

    #[test]
    fn save_keeps_a_backup() {
        let d = tempfile::tempdir().unwrap();
        let c = SlotConfig::parse(OK).unwrap();
        c.save(d.path()).unwrap();
        assert!(!d.path().join("crow.toml.bak").exists());
        std::fs::write(d.path().join("crow.toml"), "# hand edit\n".to_string() + &c.render()).unwrap();
        c.save(d.path()).unwrap();
        assert!(std::fs::read_to_string(d.path().join("crow.toml.bak")).unwrap().starts_with("# hand edit"));
        assert_eq!(SlotConfig::load(d.path()).unwrap().projects, c.projects);
        // A slot folder's sandbox.toml reads the same way.
        std::fs::write(d.path().join("sandbox.toml"), OK).unwrap();
        assert_eq!(SlotConfig::load_file(&d.path().join("sandbox.toml")).unwrap().projects, c.projects);
        assert!(SlotConfig::load_file(&d.path().join("nope.toml")).unwrap_err().contains("No nope.toml"));
    }
}
