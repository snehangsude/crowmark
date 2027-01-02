//! What Claude Code may run in a card's worktree, as its permission rules.
//!
//! Checked against Claude Code 2.1.358 (see tests/fakes/claude_contract.py):
//! a deny rule beats an ask rule, which beats any allow, wherever each comes
//! from (the command line, your settings, the repo's) and in every
//! permission mode, bypass included. Rules see the parsed command: a path or
//! quotes around the program, `cd x && …`, `env`, `sudo`, `timeout`, `xargs`
//! and `$(…)` don't hide it. Scripts, heredocs and other interpreters do
//! (SECURITY.md lists them).
//!
//! The terraform rules are in `terraform_rules.json`, which the contract
//! script reads too. `{t}` stands for each of its programs.
//! - Background runs never run it.
//! - In a session you drive, Claude asks every time. What changes
//!   infrastructure or state is denied, and so is what isn't known: rules
//!   can't say "all but these", so every subcommand with a first letter that
//!   none of the askable ones has is denied, and the known ones among the
//!   rest by name. What's left asks.

use serde::Deserialize;
use std::sync::LazyLock;

pub const NO_PUSH: &str = "Bash(git push:*)";

#[derive(Deserialize)]
struct Terraform {
    programs: Vec<String>,
    background_deny: Vec<String>,
    wrapped_deny: Vec<String>,
    session_ask: Vec<String>,
    session_deny: Vec<String>,
}

static TERRAFORM: LazyLock<Terraform> = LazyLock::new(|| serde_json::from_str(include_str!("terraform_rules.json")).expect("terraform_rules.json"));

impl Terraform {
    fn each(&self, rules: &[String]) -> Vec<String> {
        rules.iter().flat_map(|r| self.programs.iter().map(move |t| r.replace("{t}", t))).collect()
    }
}

/// The `--disallowedTools` of a background build: no terraform, and no push
/// (only Crowmark pushes, after a credential scan).
pub fn background_denied() -> Vec<String> {
    let t = &*TERRAFORM;
    let mut v = t.each(&t.background_deny);
    v.push(NO_PUSH.into());
    v.extend(t.each(&t.wrapped_deny));
    v
}

/// The options of every session you drive. (`--disallowedTools` last: it
/// takes every argument up to the next option.)
pub fn session_args() -> Vec<String> {
    let t = &*TERRAFORM;
    let mut deny = t.each(&t.session_deny);
    deny.extend(t.each(&t.wrapped_deny));
    let settings = serde_json::json!({"permissions": {"ask": t.each(&t.session_ask), "deny": deny}});
    vec!["--settings".into(), settings.to_string(), "--disallowedTools".into(), NO_PUSH.into()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terraform_rules() {
        let bg = background_denied();
        for r in ["Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)", NO_PUSH, "Bash(bash -*terraform *)"] {
            assert!(bg.iter().any(|b| b == r), "{r}");
        }
        let args = session_args();
        assert_eq!((args[0].as_str(), &args[2..]), ("--settings", &["--disallowedTools".to_string(), NO_PUSH.to_string()][..]));
        let s: serde_json::Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(s["permissions"]["ask"], serde_json::json!(["Bash(terraform:*)", "Bash(tofu:*)", "Bash(terragrunt:*)"]));
        assert!(s["permissions"].get("allow").is_none());
        let deny: Vec<&str> = s["permissions"]["deny"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        for p in ["terraform", "tofu", "terragrunt"] {
            // By its first letter, or by name.
            for sub in ["apply", "destroy", "import", "state", "taint", "untaint", "workspace", "force-unlock", "login", "run-all", "run", "zzz"] {
                let by_letter = format!("Bash({p} {}*)", &sub[..1]);
                let by_name = format!("Bash({p} {sub} *)");
                assert!(deny.contains(&by_letter.as_str()) || deny.contains(&by_name.as_str()), "{p} {sub}");
            }
            for sub in ["plan", "init", "validate", "fmt", "show", "output", "version", "providers"] {
                assert!(!deny.contains(&format!("Bash({p} {}*)", &sub[..1]).as_str()), "{p} {sub} can be asked for");
            }
        }
        // It goes on a command line: Windows takes 32 767 characters.
        assert!(args[1].len() < 16_000, "{}", args[1].len());
    }
}
