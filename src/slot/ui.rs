//! Terminal output for the CLI (formerly slot's `ui.py`): short, coloured when
//! stderr is a terminal.

use std::io::IsTerminal;

fn paint(code: &str, s: &str) -> String {
    if std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none() {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}

pub fn step(msg: &str) { eprintln!("{} {msg}", paint("1;36", "▸")); }
pub fn info(msg: &str) { eprintln!("  {}", paint("2", msg)); }
pub fn ok(msg: &str) { eprintln!("  {} {msg}", paint("32", "✓")); }
pub fn warn(msg: &str) { eprintln!("  {} {msg}", paint("33", "!")); }
pub fn error(msg: &str) { eprintln!("{} {msg}", paint("1;31", "✗")); }
pub fn heading(msg: &str) { eprintln!("\n{}", paint("1", msg)); }

fn read_answer(prompt: &str) -> Option<String> {
    use std::io::Write;
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    match std::io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None, // EOF: take the default
        Ok(_) => Some(line.trim().to_string()),
    }
}

/// Free-text question; blank (or EOF) means `default`.
pub fn ask(prompt: &str, default: &str) -> String {
    let shown = if default.is_empty() { format!("{prompt}: ") } else { format!("{prompt} [{default}]: ") };
    match read_answer(&shown) {
        Some(a) if !a.is_empty() => a,
        _ => default.to_string(),
    }
}

/// Yes/no; blank (or EOF) means `default`.
pub fn confirm(prompt: &str, default: bool) -> bool {
    loop {
        let a = read_answer(&format!("{prompt} {} ", if default { "[Y/n]" } else { "[y/N]" }));
        match a.as_deref().map(str::to_ascii_lowercase).as_deref() {
            None | Some("") => return default,
            Some("y" | "yes") => return true,
            Some("n" | "no") => return false,
            _ => eprintln!("  please answer y or n"),
        }
    }
}
