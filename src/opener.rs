//! "Open in terminal": Crowmark opens your terminal app running
//! `crowmark attach <card>` (see `attach`), so a card's session shows up in
//! a terminal window of yours.
//!
//! The command carries the server's URL and the admin token's *file*
//! (`--url`, `--token-file`): never the token itself, which stays in that
//! private file. (If the token comes from CROWMARK_ADMIN_TOKEN instead, it
//! reaches the terminal through the environment, as for any child process.)
//!
//! - Linux: `$TERMINAL`, then x-terminal-emulator, gnome-terminal, konsole,
//!   kitty, alacritty, wezterm, xterm; needs DISPLAY or WAYLAND_DISPLAY. A
//!   systemd user service often starts before the desktop: then they (and
//!   XAUTHORITY, DBUS_SESSION_BUS_ADDRESS, XDG_RUNTIME_DIR) are read from
//!   the user manager (`systemctl --user show-environment`) when needed.
//! - macOS: a `.command` file opened with `open -a Terminal` (or the app in
//!   `$TERMINAL`, e.g. iTerm).
//! - Windows: Windows Terminal (`wt.exe`) if it's there, else `cmd /c start`.
//!
//! In the Docker image, or with no desktop, nothing opens: the caller gets
//! the exact command to paste instead.
//!
//! What to run is worked out by pure functions (tested on every OS); `open`
//! only spawns.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Linux terminals, in the order tried after `$TERMINAL`.
pub const LINUX_TERMINALS: &[&str] = &["x-terminal-emulator", "gnome-terminal", "konsole", "kitty", "alacritty", "wezterm", "xterm"];

/// Desktop session variables a terminal needs to open a window.
pub const DESKTOP_ENV: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP"];

/// `crowmark attach` for one card, against this server.
#[derive(Debug, Clone)]
pub struct Attach {
    /// This program.
    pub exe: String,
    pub card: String,
    pub url: String,
    /// The admin token's file (None: the token comes from the environment).
    pub token_file: Option<String>,
}

/// Card ids are what the board makes (hex); anything else isn't put on a command line.
pub fn valid_card(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Attach {
    /// The arguments after the program.
    pub fn args(&self, pause_at_end: bool) -> Vec<String> {
        let mut a = vec!["attach".to_string(), self.card.clone(), "--url".into(), self.url.clone()];
        if let Some(f) = &self.token_file {
            a.extend(["--token-file".to_string(), f.clone()]);
        }
        if pause_at_end {
            a.push("--pause-at-end".into());
        }
        a
    }

    /// The whole command, program first.
    pub fn argv(&self, pause_at_end: bool) -> Vec<String> {
        let mut v = vec![self.exe.clone()];
        v.extend(self.args(pause_at_end));
        v
    }
}

/// One word for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    crate::slot::sbx::shell_quote(s)
}

/// One word for PowerShell (single quotes; a quote inside is doubled).
pub fn ps_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:\\".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}

/// What you paste to attach yourself: in the Docker image, through `docker
/// compose exec` (the command runs inside the container, which has the
/// token); else this program, quoted for your shell (PowerShell on Windows).
pub fn paste_command(a: &Attach, windows: bool, container: bool) -> String {
    if container {
        let mut v = vec!["docker compose exec crowmark crowmark".to_string()];
        v.extend(a.args(false).iter().map(|s| sh_quote(s)));
        return v.join(" ");
    }
    if windows {
        let mut v = vec![format!("& {}", ps_quote(&a.exe))];
        v.extend(a.args(false).iter().map(|s| ps_quote(s)));
        return v.join(" ");
    }
    a.argv(false).iter().map(|s| sh_quote(s)).collect::<Vec<_>>().join(" ")
}

/// How to run `cmd` in terminal program `term` (a name or a path).
pub fn linux_argv(term: &str, cmd: &[String]) -> Vec<String> {
    let name = Path::new(term).file_name().and_then(|n| n.to_str()).unwrap_or(term);
    let mut v = vec![term.to_string()];
    match name {
        "gnome-terminal" | "kgx" | "ptyxis" => v.push("--".into()),
        "wezterm" => v.extend(["start".to_string(), "--".to_string()]),
        // The program comes after the options (an absolute path, never taken for one).
        "kitty" | "foot" => {}
        "xfce4-terminal" | "terminator" | "tilix" => v.push("-x".into()),
        // xterm's convention, which x-terminal-emulator (Debian policy), konsole,
        // alacritty and most others follow: -e and the program with its arguments.
        _ => v.push("-e".into()),
    }
    v.extend(cmd.iter().cloned());
    v
}

/// The terminals to try, in order: `$TERMINAL` (if set), then the list.
pub fn linux_candidates(terminal: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = terminal.map(str::trim).filter(|t| !t.is_empty()).map(|t| vec![t.to_string()]).unwrap_or_default();
    v.extend(LINUX_TERMINALS.iter().map(|s| s.to_string()));
    v
}

/// The desktop variables to give a terminal: ours, else (for what we lack)
/// the systemd user manager's. None if there's no display at all.
pub fn desktop_env(own: &BTreeMap<String, String>, systemd: Option<&str>) -> Option<BTreeMap<String, String>> {
    let has_display = |m: &BTreeMap<String, String>| ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|k| m.get(*k).is_some_and(|v| !v.is_empty()));
    let pick = |m: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        DESKTOP_ENV.iter().filter_map(|k| m.get(*k).filter(|v| !v.is_empty()).map(|v| (k.to_string(), v.clone()))).collect()
    };
    if has_display(own) {
        return Some(pick(own));
    }
    let manager: BTreeMap<String, String> = systemd.unwrap_or("").lines()
        .filter_map(|l| l.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect();
    if !has_display(&manager) {
        return None;
    }
    let mut env = pick(&manager);
    env.extend(pick(own)); // ours win where we have them
    Some(env)
}

/// A `.command` file for macOS: removes itself, then runs `cmd`.
pub fn mac_script(cmd: &[String]) -> String {
    format!("#!/bin/sh\n# Written by Crowmark to open your terminal on a card's session.\nrm -f -- \"$0\"\nexec {}\n",
        cmd.iter().map(|s| sh_quote(s)).collect::<Vec<_>>().join(" "))
}

/// One argument on a Windows command line, refused if it has what `cmd`
/// (`%`, `"`) or Windows Terminal (`;`) would read as their own.
fn win_word(s: &str, wt: bool) -> Result<String, String> {
    if s.chars().any(|c| c.is_control() || c == '%' || c == '"') || (wt && s.contains(';')) {
        return Err(format!("{s:?} can't be passed to a Windows terminal safely"));
    }
    Ok(format!("\"{s}\""))
}

/// `wt.exe` arguments: a new window running `cmd`.
pub fn wt_command_line(cmd: &[String]) -> Result<String, String> {
    let words = cmd.iter().map(|s| win_word(s, true)).collect::<Result<Vec<_>, _>>()?;
    Ok(format!("-w new {}", words.join(" ")))
}

/// `cmd.exe` arguments: `start` a new console window running `cmd`. Every
/// word quoted, so `&`, `|`, `^`, `<`, `>` and spaces are plain text.
pub fn start_command_line(cmd: &[String]) -> Result<String, String> {
    let words = cmd.iter().map(|s| win_word(s, false)).collect::<Result<Vec<_>, _>>()?;
    Ok(format!("/d /c start \"Crowmark\" {}", words.join(" ")))
}

/// `name` as found on `path` (a PATH value), or as given if it's a path.
pub fn find_program(name: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return is_program(p).then(|| p.to_path_buf());
    }
    std::env::split_paths(path?).map(|d| d.join(name)).find(|c| is_program(c))
}

fn is_program(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// What happened.
#[derive(Debug, Clone, PartialEq)]
pub enum Opened {
    /// A terminal window is opening (this program).
    Yes { terminal: String },
    /// Nothing opened: paste this, because `why`.
    Paste { command: String, why: String },
}

/// Open your terminal attached to the card. Blocking (waits a moment to
/// catch a terminal that fails at once): call it off the async workers.
pub fn open(a: &Attach, data_dir: &Path, token_env: Option<&str>) -> Opened {
    let paste = |why: String| Opened::Paste { command: paste_command(a, cfg!(windows), crate::config::in_container()), why };
    if crate::config::in_container() {
        return paste("Crowmark runs in a container: it can't open windows on your desktop".into());
    }
    match os::open(a, data_dir, token_env) {
        Ok(terminal) => Opened::Yes { terminal },
        Err(why) => paste(why),
    }
}

/// Run `program args…` detached from Crowmark (its own process group, no
/// stdio), with `env` added. Fails if it exits with an error at once.
fn spawn(program: &Path, args: &[String], raw: Option<&str>, env: &BTreeMap<String, String>, token_env: Option<&str>) -> Result<(), String> {
    let mut c = std::process::Command::new(program);
    c.args(args).envs(env).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if let Some(t) = token_env {
        c.env("CROWMARK_ADMIN_TOKEN", t);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Not in Crowmark's process group: Ctrl+C on `crowmark serve` doesn't close your window.
        c.process_group(0);
    }
    #[cfg(windows)]
    if let Some(r) = raw {
        use std::os::windows::process::CommandExt;
        c.raw_arg(r);
    }
    #[cfg(not(windows))]
    let _ = raw;
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", program.display()))?;
    // Most terminals hand the window over and exit 0, or stay up with it;
    // one that can't open a window says so by failing quickly.
    let end = std::time::Instant::now() + std::time::Duration::from_millis(1500);
    loop {
        match child.try_wait() {
            Ok(Some(st)) if !st.success() => return Err(format!("{} exited with {st}", program.display())),
            Ok(Some(_)) => return Ok(()),
            Ok(None) if std::time::Instant::now() > end => {
                std::thread::spawn(move || { let _ = child.wait(); });
                return Ok(());
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod os {
    use super::*;

    pub fn open(a: &Attach, _data_dir: &Path, token_env: Option<&str>) -> Result<String, String> {
        let own: BTreeMap<String, String> = std::env::vars().collect();
        let manager = if ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|k| own.get(*k).is_some_and(|v| !v.is_empty())) {
            None
        } else {
            std::process::Command::new("systemctl").args(["--user", "show-environment"]).stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::null()).output().ok().filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        };
        let env = desktop_env(&own, manager.as_deref()).ok_or_else(|| {
            "no desktop found (no DISPLAY or WAYLAND_DISPLAY; for the background service: `systemctl --user import-environment DISPLAY WAYLAND_DISPLAY XAUTHORITY`)".to_string()
        })?;
        let path = std::env::var_os("PATH");
        let cmd = a.argv(true);
        for name in linux_candidates(own.get("TERMINAL").map(String::as_str)) {
            if let Some(prog) = find_program(&name, path.as_deref()) {
                let argv = linux_argv(&prog.to_string_lossy(), &cmd);
                return spawn(&prog, &argv[1..], None, &env, token_env).map(|_| name);
            }
        }
        Err(format!("no terminal app found (set $TERMINAL, or install one of {})", LINUX_TERMINALS.join(", ")))
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;

    pub fn open(a: &Attach, data_dir: &Path, token_env: Option<&str>) -> Result<String, String> {
        let dir = data_dir.join("terminal");
        crate::private::dir(&dir)?;
        let mut b = [0u8; 6];
        getrandom::getrandom(&mut b).map_err(|e| e.to_string())?;
        let file = dir.join(format!("attach-{}-{}.command", a.card, hex::encode(b)));
        crate::private::write(&file, mac_script(&a.argv(true)).as_bytes())?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
        }
        let app = std::env::var("TERMINAL").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Terminal".into());
        let args = vec!["-a".to_string(), app.clone(), file.to_string_lossy().to_string()];
        spawn(Path::new("/usr/bin/open"), &args, None, &BTreeMap::new(), token_env).map(|_| app).map_err(|e| {
            let _ = std::fs::remove_file(&file);
            e
        })
    }
}

#[cfg(windows)]
mod os {
    use super::*;

    pub fn open(a: &Attach, _data_dir: &Path, token_env: Option<&str>) -> Result<String, String> {
        let cmd = a.argv(true);
        let path = std::env::var_os("PATH");
        if let Some(wt) = find_program("wt.exe", path.as_deref()) {
            if let Ok(line) = wt_command_line(&cmd) {
                if spawn(&wt, &[], Some(&line), &BTreeMap::new(), token_env).is_ok() {
                    return Ok("Windows Terminal".into());
                }
            }
        }
        let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into());
        spawn(Path::new(&comspec), &[], Some(&start_command_line(&cmd)?), &BTreeMap::new(), token_env).map(|_| "a console window".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att(exe: &str, token_file: Option<&str>) -> Attach {
        Attach { exe: exe.into(), card: "ab12cd34".into(), url: "http://127.0.0.1:7878".into(), token_file: token_file.map(str::to_string) }
    }

    fn m(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn the_command_never_holds_the_token() {
        let a = att("/opt/my apps/crowmark", Some("/home/me/.local/share/crowmark/admin.token"));
        assert_eq!(a.argv(true), ["/opt/my apps/crowmark", "attach", "ab12cd34", "--url", "http://127.0.0.1:7878",
            "--token-file", "/home/me/.local/share/crowmark/admin.token", "--pause-at-end"]);
        assert_eq!(att("/x", None).args(false), ["attach", "ab12cd34", "--url", "http://127.0.0.1:7878"], "env token: nothing about it");
        assert!(valid_card("ab12cd34") && !valid_card("") && !valid_card("a b") && !valid_card("a;b") && !valid_card(&"a".repeat(65)));
    }

    #[test]
    fn paste_commands_quote_for_the_shell() {
        let a = att("/home/me/it's here/crowmark", Some("/data/admin.token"));
        assert_eq!(paste_command(&a, false, false), r#"'/home/me/it'"'"'s here/crowmark' attach ab12cd34 --url http://127.0.0.1:7878 --token-file /data/admin.token"#);
        assert_eq!(paste_command(&a, false, true), "docker compose exec crowmark crowmark attach ab12cd34 --url http://127.0.0.1:7878 --token-file /data/admin.token");
        let w = att(r"C:\Users\Jo O'Neil\AppData\Local\Programs\crowmark\crowmark.exe", Some(r"C:\Users\Jo O'Neil\AppData\Roaming\crowmark\admin.token"));
        assert_eq!(paste_command(&w, true, false),
            r"& 'C:\Users\Jo O''Neil\AppData\Local\Programs\crowmark\crowmark.exe' attach ab12cd34 --url http://127.0.0.1:7878 --token-file 'C:\Users\Jo O''Neil\AppData\Roaming\crowmark\admin.token'");
    }

    #[test]
    fn linux_terminals() {
        let cmd: Vec<String> = ["/opt/my apps/crowmark", "attach", "x"].iter().map(|s| s.to_string()).collect();
        let a = |t: &str| linux_argv(t, &cmd);
        assert_eq!(a("/usr/bin/gnome-terminal"), ["/usr/bin/gnome-terminal", "--", "/opt/my apps/crowmark", "attach", "x"], "one argv, no shell");
        assert_eq!(a("wezterm"), ["wezterm", "start", "--", "/opt/my apps/crowmark", "attach", "x"]);
        assert_eq!(a("kitty"), ["kitty", "/opt/my apps/crowmark", "attach", "x"]);
        for t in ["xterm", "konsole", "alacritty", "x-terminal-emulator", "/home/me/bin/my-term"] {
            assert_eq!(a(t)[1], "-e", "{t}");
            assert_eq!(&a(t)[2..], &cmd[..]);
        }
        assert_eq!(a("xfce4-terminal")[1], "-x");
        assert_eq!(linux_candidates(Some(" foot ")), ["foot", "x-terminal-emulator", "gnome-terminal", "konsole", "kitty", "alacritty", "wezterm", "xterm"]);
        assert_eq!(linux_candidates(Some("")).len(), LINUX_TERMINALS.len());
        assert_eq!(linux_candidates(None)[0], "x-terminal-emulator");
    }

    #[test]
    fn desktop_from_us_or_the_user_manager() {
        assert_eq!(desktop_env(&m(&[("HOME", "/h")]), None), None, "no display: no desktop");
        assert_eq!(desktop_env(&m(&[("DISPLAY", "")]), Some("PATH=/x\n")), None);
        let ours = desktop_env(&m(&[("DISPLAY", ":0"), ("XAUTHORITY", "/run/x"), ("AWS_SECRET_ACCESS_KEY", "s")]), Some("WAYLAND_DISPLAY=wayland-0\n")).unwrap();
        assert_eq!(ours, m(&[("DISPLAY", ":0"), ("XAUTHORITY", "/run/x")]), "only desktop variables, ours");
        let mgr = "HOME=/h\nWAYLAND_DISPLAY=wayland-0\nXDG_RUNTIME_DIR=/run/user/1000\nDBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus\nweird line\n";
        let svc = desktop_env(&m(&[("XDG_RUNTIME_DIR", "/run/user/1000"), ("PATH", "/bin")]), Some(mgr)).unwrap();
        assert_eq!(svc, m(&[("WAYLAND_DISPLAY", "wayland-0"), ("XDG_RUNTIME_DIR", "/run/user/1000"), ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus")]));
    }

    #[test]
    fn mac_command_file() {
        let s = mac_script(&att("/Applications/Crow mark/crowmark", Some("/Users/me/Library/Application Support/crowmark/admin.token")).argv(true));
        assert!(s.starts_with("#!/bin/sh\n") && s.contains("rm -f -- \"$0\"\n"), "{s}");
        assert!(s.ends_with("exec '/Applications/Crow mark/crowmark' attach ab12cd34 --url http://127.0.0.1:7878 --token-file '/Users/me/Library/Application Support/crowmark/admin.token' --pause-at-end\n"), "{s}");
    }

    #[test]
    fn windows_command_lines() {
        let cmd = att(r"C:\Program Files\crowmark & co\crowmark.exe", Some(r"C:\Users\Jo Smith\AppData\Roaming\crowmark\admin.token")).argv(true);
        assert_eq!(start_command_line(&cmd).unwrap(),
            r#"/d /c start "Crowmark" "C:\Program Files\crowmark & co\crowmark.exe" "attach" "ab12cd34" "--url" "http://127.0.0.1:7878" "--token-file" "C:\Users\Jo Smith\AppData\Roaming\crowmark\admin.token" "--pause-at-end""#);
        assert!(wt_command_line(&cmd).unwrap().starts_with(r#"-w new "C:\Program Files\crowmark & co\crowmark.exe" "attach""#));
        let mut bad = cmd.clone();
        bad[0] = r"C:\%USERPROFILE%\crowmark.exe".into();
        assert!(start_command_line(&bad).is_err() && wt_command_line(&bad).is_err());
        bad[0] = r"C:\a;b\crowmark.exe".into();
        assert!(wt_command_line(&bad).is_err() && start_command_line(&bad).is_ok(), "; only matters to wt");
        bad[0] = "C:\\x\"y".into();
        assert!(start_command_line(&bad).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn finds_programs_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("xterm"), "").unwrap(); // not executable
        std::fs::write(b.join("xterm"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(b.join("xterm"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(find_program("xterm", Some(&path)), Some(b.join("xterm")));
        assert_eq!(find_program("kitty", Some(&path)), None);
        assert_eq!(find_program(&b.join("xterm").to_string_lossy(), None), Some(b.join("xterm")));
        assert_eq!(find_program(&a.join("xterm").to_string_lossy(), None), None);
    }
}
