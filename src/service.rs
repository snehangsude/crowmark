//! `crowmark service`: start `crowmark serve` in the background at login, for
//! this user only and without admin rights.
//!
//! - Linux: a systemd user unit (`~/.config/systemd/user/crowmark.service`).
//! - macOS: a LaunchAgent (`~/Library/LaunchAgents/dev.crowmark.serve.plist`).
//! - Windows: a Task Scheduler task "Crowmark" that runs at your logon.
//!
//! The unit, plist and task text come from pure functions below (tested on
//! every OS); the parts that call systemctl, launchctl and schtasks are thin.
//! Nothing secret is written: the command line, PATH, and the CROWMARK_*
//! settings in [`BAKED_ENV`] (never the admin token).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::config::{home_dir, Config};

pub const UNIT: &str = "crowmark.service";
pub const LABEL: &str = "dev.crowmark.serve";
pub const TASK: &str = "Crowmark";
/// Log file in the data dir (macOS and Windows; Linux uses the journal).
pub const LOG: &str = "crowmark.log";

/// Settings the service keeps if they're set when you install it. Not
/// CROWMARK_ADMIN_TOKEN (secret) or CROWMARK_URL (the CLI's). TERMINAL is
/// the terminal app "Open in terminal" uses.
pub const BAKED_ENV: &[&str] = &["CROWMARK_DATA", "CROWMARK_LISTEN", "CROWMARK_PROJECTS", "CROWMARK_ALLOWED_HOSTS", "CROWMARK_SBX", "TERMINAL"];

/// What the service runs: `exe args…` in `home`, with `env`.
#[derive(Debug, Clone)]
pub struct Plan {
    pub exe: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub home: String,
    /// Where output goes (macOS, Windows).
    pub log: String,
    /// The web UI, for descriptions.
    pub url: String,
}

/// `serve` plus the options to bake in. Paths must already be absolute.
pub fn serve_args(config: Option<&Path>) -> Result<Vec<String>, String> {
    let mut a = vec!["serve".to_string()];
    if let Some(c) = config {
        a.extend(["--config".to_string(), text(c)?]);
    }
    Ok(a)
}

fn text(p: &Path) -> Result<String, String> {
    p.to_str().map(str::to_string).ok_or_else(|| format!("{}: not valid UTF-8; use another path", p.display()))
}

/// Refuse what no service file can carry safely.
fn plain(s: &str) -> Result<&str, String> {
    if s.chars().any(char::is_control) {
        return Err(format!("{s:?}: control characters (like a newline) can't go in a service definition"));
    }
    Ok(s)
}

// ---- Linux: systemd user unit --------------------------------------------

/// One word for ExecStart=: quoted, with `\`, `"`, `%` (specifiers) and `$`
/// (variables) escaped.
pub fn systemd_word(s: &str) -> Result<String, String> {
    Ok(format!("\"{}\"", systemd_escape(plain(s)?).replace('$', "$$")))
}

fn systemd_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%")
}

pub fn systemd_unit(p: &Plan) -> Result<String, String> {
    let mut exec = vec![systemd_word(&p.exe)?];
    for a in &p.args {
        exec.push(systemd_word(a)?);
    }
    let mut env = String::new();
    for (k, v) in &p.env {
        // Environment= takes C escapes and specifiers, but no $ variables.
        env.push_str(&format!("Environment=\"{}={}\"\n", plain(k)?, systemd_escape(plain(v)?)));
    }
    Ok(format!(
        "# Written by `crowmark service install`; `crowmark service uninstall` removes it.\n\
         [Unit]\n\
         Description=Crowmark (web UI on {url})\n\
         \n\
         [Service]\n\
         ExecStart={exec}\n\
         WorkingDirectory=%h\n\
         {env}\
         Restart=on-failure\n\
         RestartSec=10\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        url = systemd_escape(plain(&p.url)?),
        exec = exec.join(" "),
    ))
}

// ---- macOS: LaunchAgent ---------------------------------------------------

pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
}

fn xml(s: &str) -> Result<String, String> {
    Ok(xml_escape(plain(s)?))
}

pub fn launchd_plist(p: &Plan) -> Result<String, String> {
    let mut args = format!("\t\t<string>{}</string>\n", xml(&p.exe)?);
    for a in &p.args {
        args.push_str(&format!("\t\t<string>{}</string>\n", xml(a)?));
    }
    let mut env = String::new();
    for (k, v) in &p.env {
        env.push_str(&format!("\t\t<key>{}</key>\n\t\t<string>{}</string>\n", xml(k)?, xml(v)?));
    }
    let log = xml(&p.log)?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by `crowmark service install`; `crowmark service uninstall` removes it. -->
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
{args}	</array>
	<key>EnvironmentVariables</key>
	<dict>
{env}	</dict>
	<key>WorkingDirectory</key>
	<string>{home}</string>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        home = xml(&p.home)?,
    ))
}

// ---- Windows: Task Scheduler ----------------------------------------------

/// One argument for a Windows command line (the rules CommandLineToArgvW and
/// the C runtime use): quoted if needed, backslashes before a quote doubled.
pub fn windows_arg(s: &str) -> String {
    if !s.is_empty() && !s.contains([' ', '\t', '"']) {
        return s.to_string();
    }
    let mut o = String::from("\"");
    let mut slashes = 0;
    for c in s.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                o.push_str(&"\\".repeat(slashes * 2 + 1));
                o.push('"');
                slashes = 0;
            }
            _ => {
                o.push_str(&"\\".repeat(slashes));
                o.push(c);
                slashes = 0;
            }
        }
    }
    o.push_str(&"\\".repeat(slashes * 2));
    o.push('"');
    o
}

/// Task Scheduler expands %VARIABLES% in a task's command and arguments, and
/// Windows paths can't hold `"`: refuse both rather than mangle them.
fn windows_text(s: &str) -> Result<&str, String> {
    let s = plain(s)?;
    if s.contains('%') || s.contains('"') {
        return Err(format!("{s:?}: a Windows task can't carry % or \" safely; use a path without them"));
    }
    Ok(s)
}

/// The task's program and arguments. It runs under a console host with no
/// window (`conhost --headless`), so neither Crowmark nor the git and sbx it
/// starts open windows; `serve --log-file` keeps the output.
pub fn task_command(p: &Plan, conhost: &str) -> Result<(String, String), String> {
    let mut args = vec!["--headless".to_string(), windows_arg(windows_text(&p.exe)?)];
    for a in &p.args {
        args.push(windows_arg(windows_text(a)?));
    }
    Ok((windows_text(conhost)?.to_string(), args.join(" ")))
}

/// Task Scheduler XML: at `user`'s logon, as `user`, not elevated, no time
/// limit, also on battery.
pub fn task_xml(p: &Plan, user: &str, conhost: &str) -> Result<String, String> {
    let (command, args) = task_command(p, conhost)?;
    let user = xml(user)?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Crowmark (web UI on {url}). Written by `crowmark service install`; `crowmark service uninstall` removes it.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>5</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{args}</Arguments>
      <WorkingDirectory>{home}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        url = xml(&p.url)?,
        command = xml(&command)?,
        args = xml(&args)?,
        home = xml(windows_text(&p.home)?)?,
    ))
}

/// schtasks reads task XML as UTF-16 (little-endian, with a byte order mark).
pub fn utf16le(s: &str) -> Vec<u8> {
    let mut b = vec![0xFF, 0xFE];
    for u in s.encode_utf16() {
        b.extend(u.to_le_bytes());
    }
    b
}

// ---- serve --log-file ------------------------------------------------------

/// Over `max` bytes, the log moves to `<path>.1` (replacing an older one).
fn rotate(path: &Path, max: u64) {
    if std::fs::metadata(path).map(|m| m.len() > max).unwrap_or(false) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, old);
    }
}

/// Send this process's stdout and stderr (and so its children's) to `path`,
/// appending. Over 10 MB, the old log moves to `<path>.1` first.
pub fn redirect_output(path: &Path) -> Result<(), String> {
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    rotate(path, 10 << 20);
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let f = o.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    redirect_std(f).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(unix)]
fn redirect_std(f: std::fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn dup2(old: i32, new: i32) -> i32;
    }
    for fd in [1, 2] {
        // SAFETY: dup2 on a file descriptor we own; fds 1 and 2 are ours to replace.
        if unsafe { dup2(f.as_raw_fd(), fd) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn redirect_std(f: std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::IntoRawHandle;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetStdHandle(which: u32, handle: *mut std::ffi::c_void) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    // Kept open for the life of the process. Rust's stdout/stderr look the
    // handle up on every write, and children inherit it.
    let h = f.into_raw_handle();
    for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: h is a valid, open file handle we leak on purpose.
        if unsafe { SetStdHandle(which, h) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn redirect_std(_f: std::fs::File) -> std::io::Result<()> {
    Err(std::io::Error::other("--log-file isn't supported here"))
}

/// Linux: a tip if this shell has a desktop the systemd user manager doesn't
/// know about (so the service couldn't open terminal windows on it).
pub fn desktop_tip(own: &std::collections::BTreeMap<String, String>, manager: &str) -> Option<String> {
    let have: Vec<&str> = ["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"].into_iter().filter(|k| own.get(*k).is_some_and(|v| !v.is_empty())).collect();
    let known = crate::opener::desktop_env(&Default::default(), Some(manager)).is_some();
    (!have.is_empty() && !known && have.iter().any(|k| *k != "XAUTHORITY")).then(|| format!(
        "For Open in terminal, give the service your desktop: systemctl --user import-environment {} (your desktop may do this at login)", have.join(" ")))
}

// ---- the CLI ---------------------------------------------------------------

/// Is a Crowmark answering at `url`?
pub fn answering(url: &str) -> bool {
    ureq::get(&format!("{url}/api/health")).timeout(Duration::from_secs(2)).call()
        .ok().and_then(|r| r.into_json::<serde_json::Value>().ok())
        .map(|v| v["service"] == "crowmark").unwrap_or(false)
}

fn wait_for(url: &str, up: bool, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if answering(url) == up {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Run a command; Ok(stdout) if it exits 0, else Err(what it said).
fn run(cmd: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(cmd).args(args).output().map_err(|e| format!("{cmd}: {e}"))?;
    let say = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    if out.status.success() {
        Ok(say(&out.stdout))
    } else {
        let msg = [say(&out.stderr), say(&out.stdout)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("; ");
        Err(format!("`{cmd} {}` failed: {}", args.join(" "), if msg.is_empty() { out.status.to_string() } else { msg }))
    }
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// What `service install` was given.
pub struct Install {
    /// The settings file, if one was used (made absolute).
    pub config: Option<PathBuf>,
}

pub fn url(cfg: &Config) -> String {
    format!("http://{}", cfg.listen)
}

/// The plan for this machine: this exe, absolute paths, the environment to keep.
pub fn plan(cfg: &Config, i: &Install) -> Result<Plan, String> {
    let exe = std::env::current_exe().map_err(|e| format!("can't find this program's path: {e}"))?;
    let abs = |p: &Path| std::path::absolute(p).map_err(|e| format!("{}: {e}", p.display()));
    let config = i.config.as_deref().map(abs).transpose()?;
    let mut args = serve_args(config.as_deref())?;
    let log = cfg.data_dir.join(LOG);
    if cfg!(windows) {
        args.extend(["--log-file".to_string(), text(&log)?]);
    }
    let mut env = Vec::new();
    if !cfg!(windows) {
        if let Some(p) = std::env::var_os("PATH") {
            env.push(("PATH".to_string(), p.into_string().map_err(|_| "PATH isn't valid UTF-8".to_string())?));
        }
        for k in BAKED_ENV {
            if let Some(v) = std::env::var_os(k).filter(|v| !v.is_empty()) {
                // Paths relative to here would mean something else to the service.
                let path = matches!(*k, "CROWMARK_DATA" | "CROWMARK_PROJECTS") || (*k == "CROWMARK_SBX" && Path::new(&v).components().count() > 1);
                let v = if path { abs(Path::new(&v))?.into_os_string() } else { v };
                env.push((k.to_string(), v.into_string().map_err(|_| format!("{k} isn't valid UTF-8"))?));
            }
        }
    }
    Ok(Plan { exe: text(&exe)?, args, env, home: text(&home_dir())?, log: text(&log)?, url: url(cfg) })
}

/// `crowmark service install`. Returns the exit code.
pub fn install(cfg: &Config, i: &Install) -> Result<i32, String> {
    let p = plan(cfg, i)?;
    crate::private::dir(&cfg.data_dir)?;
    if cfg!(windows) {
        for k in BAKED_ENV {
            if std::env::var_os(k).is_some() {
                println!("note: {k} is set here; the task only sees it if it's saved for your user (setx), or put it in crowmark.toml");
            }
        }
    }
    os::stop_for_reinstall(&p)?;
    if answering(&p.url) {
        return Err(format!("something already answers at {} (a `crowmark serve` in a terminal?). Stop it, then run `crowmark service install` again", p.url));
    }
    let what = os::install(&p)?;
    println!("✓ installed: {what}");
    println!("  runs: {} {}", p.exe, p.args.join(" "));
    print!("  starting…");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    if wait_for(&p.url, true, 30) {
        println!("\r✓ running at {}  (sign in with `crowmark token show`)", p.url);
    } else {
        println!("\r! started, but nothing answers at {} yet. Logs: {}", p.url, os::logs(&p.log));
    }
    for tip in os::tips(&p.log) {
        println!("  {tip}");
    }
    Ok(0)
}

/// `crowmark service uninstall`.
pub fn uninstall(cfg: &Config) -> Result<i32, String> {
    let url = url(cfg);
    match os::uninstall()? {
        None => println!("not installed"),
        Some(what) => {
            println!("✓ removed {what}");
            if !wait_for(&url, false, 15) {
                println!("! something still answers at {url}: {}", os::still_running_hint());
            }
        }
    }
    Ok(0)
}

/// `crowmark service status`: 0 if installed and answering.
pub fn status(cfg: &Config) -> Result<i32, String> {
    let url = url(cfg);
    let up = answering(&url);
    let st = os::status();
    let running = match (st.installed.is_some(), st.running, up) {
        (true, Some(true) | None, true) => format!("yes, at {url}"),
        (true, Some(true), false) => format!("yes, but nothing answers at {url} yet"),
        (_, _, true) => format!("not as a service, but something answers at {url}"),
        _ => "no".to_string(),
    };
    match &st.installed {
        Some(what) => println!("installed  {what}"),
        None => println!("installed  no (`crowmark service install`)"),
    }
    println!("running    {running}");
    if st.installed.is_some() {
        println!("logs       {}", os::logs(&text(&cfg.data_dir.join(LOG))?));
    }
    Ok(if st.installed.is_some() && up { 0 } else { 3 })
}

pub struct Status {
    /// Where it's registered, if it is.
    pub installed: Option<String>,
    /// The service manager's view (None: it can't tell; the URL decides).
    pub running: Option<bool>,
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;

    pub fn unit_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(|| home_dir().join(".config"));
        base.join("systemd/user").join(UNIT)
    }

    fn systemctl(args: &[&str]) -> Result<String, String> {
        let mut a = vec!["--user"];
        a.extend(args);
        run("systemctl", &a).map_err(|e| format!("{e}\n  (needs a systemd user session: are you logged in through systemd, not just su or a container?)"))
    }

    pub fn stop_for_reinstall(_p: &Plan) -> Result<(), String> {
        if unit_path().exists() {
            let _ = systemctl(&["stop", UNIT]);
        }
        Ok(())
    }

    pub fn install(p: &Plan) -> Result<String, String> {
        let path = unit_path();
        write_file(&path, systemd_unit(p)?.as_bytes())?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", UNIT])?;
        systemctl(&["restart", UNIT])?;
        Ok(format!("{} (starts at login)", path.display()))
    }

    pub fn uninstall() -> Result<Option<String>, String> {
        let path = unit_path();
        if !path.exists() {
            return Ok(None);
        }
        let _ = systemctl(&["disable", "--now", UNIT]);
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let _ = systemctl(&["daemon-reload"]);
        Ok(Some(path.display().to_string()))
    }

    pub fn status() -> Status {
        let path = unit_path();
        let installed = path.exists().then(|| {
            let enabled = systemctl(&["is-enabled", UNIT]).map(|s| s == "enabled").unwrap_or(false);
            format!("{}{}", path.display(), if enabled { " (starts at login)" } else { " (not enabled: `crowmark service install` again)" })
        });
        let running = installed.as_ref().map(|_| systemctl(&["is-active", UNIT]).map(|s| s == "active").unwrap_or(false));
        Status { installed, running }
    }

    pub fn logs(_log: &str) -> String {
        "journalctl --user -u crowmark".into()
    }

    pub fn tips(log: &str) -> Vec<String> {
        let user = std::env::var("USER").unwrap_or_default();
        let linger = run("loginctl", &["show-user", &user, "--property=Linger"]).map(|s| s.trim() == "Linger=yes").unwrap_or(false);
        let mut t = vec![format!("logs: {}", logs(log))];
        if !linger {
            t.push("It runs while you're logged in. To keep it running after you log out (and start at boot): loginctl enable-linger".into());
        }
        // Open in terminal reads the desktop's variables from the user manager
        // when it needs them; some desktops don't put them there.
        let manager = systemctl(&["show-environment"]).unwrap_or_default();
        if let Some(t2) = desktop_tip(&std::env::vars().collect(), &manager) {
            t.push(t2);
        }
        t
    }

    pub fn still_running_hint() -> String {
        "a `crowmark serve` started some other way? Stop it there".into()
    }
}

#[cfg(target_os = "macos")]
mod os {
    use super::*;

    pub fn plist_path() -> PathBuf {
        home_dir().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
    }

    fn domain() -> Result<String, String> {
        Ok(format!("gui/{}", run("id", &["-u"])?))
    }

    fn stop() -> Result<bool, String> {
        let svc = format!("{}/{LABEL}", domain()?);
        if run("launchctl", &["print", &svc]).is_err() {
            return Ok(false);
        }
        if run("launchctl", &["bootout", &svc]).is_err() {
            let _ = run("launchctl", &["unload", "-w", &plist_path().to_string_lossy()]);
        }
        Ok(true)
    }

    pub fn stop_for_reinstall(_p: &Plan) -> Result<(), String> {
        stop().map(|_| ())
    }

    pub fn install(p: &Plan) -> Result<String, String> {
        let path = plist_path();
        write_file(&path, launchd_plist(p)?.as_bytes())?;
        let file = path.to_string_lossy().to_string();
        let domain = domain()?;
        // Just after a bootout, bootstrap can fail for a moment.
        let mut last = String::new();
        for _ in 0..5 {
            match run("launchctl", &["bootstrap", &domain, &file]) {
                Ok(_) => return Ok(format!("{} (starts at login)", path.display())),
                Err(e) => last = e,
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        run("launchctl", &["load", "-w", &file]).map_err(|e| format!("{last}\n{e}"))?;
        Ok(format!("{} (starts at login)", path.display()))
    }

    pub fn uninstall() -> Result<Option<String>, String> {
        let path = plist_path();
        let was = stop()?;
        if !path.exists() {
            return Ok(was.then(|| LABEL.to_string()));
        }
        std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Some(path.display().to_string()))
    }

    pub fn status() -> Status {
        let path = plist_path();
        let printed = domain().and_then(|d| run("launchctl", &["print", &format!("{d}/{LABEL}")]));
        let installed = path.exists().then(|| format!("{}{}", path.display(), if printed.is_ok() { " (starts at login)" } else { " (not loaded: `crowmark service install` again)" }));
        let running = installed.as_ref().map(|_| printed.map(|s| s.contains("state = running")).unwrap_or(false));
        Status { installed, running }
    }

    pub fn logs(log: &str) -> String {
        log.to_string()
    }

    pub fn tips(log: &str) -> Vec<String> {
        vec![format!("logs: {log}")]
    }

    pub fn still_running_hint() -> String {
        "a `crowmark serve` started some other way? Stop it there".into()
    }
}

#[cfg(windows)]
mod os {
    use super::*;

    fn exists() -> bool {
        run("schtasks", &["/Query", "/TN", TASK]).is_ok()
    }

    fn user() -> Result<String, String> {
        let name = std::env::var("USERNAME").map_err(|_| "USERNAME isn't set".to_string())?;
        Ok(match std::env::var("USERDOMAIN") {
            Ok(d) if !d.is_empty() => format!("{d}\\{name}"),
            _ => name,
        })
    }

    pub fn stop_for_reinstall(p: &Plan) -> Result<(), String> {
        if exists() && run("schtasks", &["/End", "/TN", TASK]).is_ok() {
            wait_for(&p.url, false, 15);
        }
        Ok(())
    }

    pub fn install(p: &Plan) -> Result<String, String> {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let conhost = format!(r"{root}\System32\conhost.exe");
        let xml = task_xml(p, &user()?, &conhost)?;
        let file = std::env::temp_dir().join(format!("crowmark-task-{}.xml", std::process::id()));
        write_file(&file, &utf16le(&xml))?;
        let made = run("schtasks", &["/Create", "/TN", TASK, "/XML", &file.to_string_lossy(), "/F"]);
        let _ = std::fs::remove_file(&file);
        made?;
        run("schtasks", &["/Run", "/TN", TASK])?;
        Ok(format!("Task Scheduler task \"{TASK}\" (starts at logon)"))
    }

    pub fn uninstall() -> Result<Option<String>, String> {
        if !exists() {
            return Ok(None);
        }
        let _ = run("schtasks", &["/End", "/TN", TASK]);
        run("schtasks", &["/Delete", "/TN", TASK, "/F"])?;
        Ok(Some(format!("Task Scheduler task \"{TASK}\"")))
    }

    pub fn status() -> Status {
        let installed = exists().then(|| format!("Task Scheduler task \"{TASK}\" (starts at logon)"));
        Status { installed, running: None }
    }

    pub fn logs(log: &str) -> String {
        log.to_string()
    }

    pub fn tips(log: &str) -> Vec<String> {
        vec![format!("logs: {log}")]
    }

    pub fn still_running_hint() -> String {
        "end it in Task Manager (crowmark.exe), or `taskkill /IM crowmark.exe /F`".into()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod os {
    use super::*;
    const NO: &str = "`crowmark service` supports Linux (systemd), macOS and Windows";
    pub fn stop_for_reinstall(_p: &Plan) -> Result<(), String> { Err(NO.into()) }
    pub fn install(_p: &Plan) -> Result<String, String> { Err(NO.into()) }
    pub fn uninstall() -> Result<Option<String>, String> { Err(NO.into()) }
    pub fn status() -> Status { Status { installed: None, running: None } }
    pub fn logs(_log: &str) -> String { String::new() }
    pub fn tips(_log: &str) -> Vec<String> { vec![] }
    pub fn still_running_hint() -> String { String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(exe: &str, args: &[&str], home: &str, log: &str) -> Plan {
        Plan {
            exe: exe.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            env: vec![("PATH".into(), "/opt/homebrew/bin:/usr/bin:/my tools".into())],
            home: home.into(),
            log: log.into(),
            url: "http://127.0.0.1:7878".into(),
        }
    }

    #[test]
    fn serve_args_carry_the_options() {
        let a = serve_args(Some(Path::new("/etc/cm b/crowmark.toml"))).unwrap();
        assert_eq!(a, ["serve", "--config", "/etc/cm b/crowmark.toml"]);
        assert_eq!(serve_args(None).unwrap(), ["serve"]);
    }

    #[test]
    fn systemd_unit_quotes_every_word() {
        let p = plan("/home/me/my apps/crowmark", &["serve", "--config", r#"/home/me/it's "here"/100%$HOME\x"#], "/home/me", "");
        let u = systemd_unit(&p).unwrap();
        let exec = u.lines().find(|l| l.starts_with("ExecStart=")).unwrap();
        assert_eq!(exec, r#"ExecStart="/home/me/my apps/crowmark" "serve" "--config" "/home/me/it's \"here\"/100%%$$HOME\\x""#);
        assert!(u.contains("Environment=\"PATH=/opt/homebrew/bin:/usr/bin:/my tools\"\n"), "{u}");
        for want in ["Restart=on-failure\n", "WorkingDirectory=%h\n", "WantedBy=default.target\n", "Description=Crowmark (web UI on http://127.0.0.1:7878)\n"] {
            assert!(u.contains(want), "{want} in {u}");
        }
        let mut p2 = p.clone();
        p2.env = vec![("CROWMARK_DATA".into(), r#"/d/50%"$x"#.into())];
        assert!(systemd_unit(&p2).unwrap().contains(r#"Environment="CROWMARK_DATA=/d/50%%\"$x""#));
        p2.args.push("a\nExecStartPre=/bin/evil".into());
        assert!(systemd_unit(&p2).unwrap_err().contains("control characters"));
    }

    #[test]
    fn launchd_plist_escapes_xml() {
        let p = plan("/Users/me/Apps & Tools/crowmark", &["serve", "--config", "/Users/me/<cfg> \"one\""], "/Users/me", "/Users/me/Library/Application Support/crowmark/crowmark.log");
        let x = launchd_plist(&p).unwrap();
        assert!(x.contains("<string>/Users/me/Apps &amp; Tools/crowmark</string>\n\t\t<string>serve</string>\n\t\t<string>--config</string>\n\t\t<string>/Users/me/&lt;cfg&gt; &quot;one&quot;</string>\n\t</array>"), "{x}");
        assert!(x.contains("<key>Label</key>\n\t<string>dev.crowmark.serve</string>"));
        assert!(x.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(x.contains("<key>SuccessfulExit</key>\n\t\t<false/>"), "restarts only after a crash");
        assert!(x.contains("<key>StandardErrorPath</key>\n\t<string>/Users/me/Library/Application Support/crowmark/crowmark.log</string>"));
        assert!(x.contains("<key>PATH</key>\n\t\t<string>/opt/homebrew/bin:/usr/bin:/my tools</string>"));
        assert!(x.contains("<key>WorkingDirectory</key>\n\t<string>/Users/me</string>"));
        let mut bad = p.clone();
        bad.exe = "/x\u{1}".into();
        assert!(launchd_plist(&bad).is_err());
    }

    #[test]
    fn windows_args_round_trip() {
        assert_eq!(windows_arg("serve"), "serve");
        assert_eq!(windows_arg(r"C:\Users\me\AppData\Local\Programs\crowmark\crowmark.exe"), r"C:\Users\me\AppData\Local\Programs\crowmark\crowmark.exe");
        assert_eq!(windows_arg(r"C:\Program Files\crowmark\crowmark.exe"), r#""C:\Program Files\crowmark\crowmark.exe""#);
        assert_eq!(windows_arg(r"C:\my files\"), r#""C:\my files\\""#, "a trailing backslash mustn't escape the closing quote");
        assert_eq!(windows_arg(r#"a "b" c"#), r#""a \"b\" c""#);
        assert_eq!(windows_arg(""), r#""""#);
    }

    #[test]
    fn task_xml_runs_hidden_at_logon() {
        let p = plan(r"C:\Users\Jo Smith\AppData\Local\Programs\crowmark\crowmark.exe",
            &["serve", "--config", r"D:\configs & things\my config\", "--log-file", r"C:\Users\Jo Smith\AppData\Roaming\crowmark\crowmark.log"],
            r"C:\Users\Jo Smith", "");
        let x = task_xml(&p, r"PC\Jo Smith", r"C:\Windows\System32\conhost.exe").unwrap();
        assert!(x.contains(r"<Command>C:\Windows\System32\conhost.exe</Command>"), "{x}");
        assert!(x.contains(r#"<Arguments>--headless &quot;C:\Users\Jo Smith\AppData\Local\Programs\crowmark\crowmark.exe&quot; serve --config &quot;D:\configs &amp; things\my config\\&quot; --log-file &quot;C:\Users\Jo Smith\AppData\Roaming\crowmark\crowmark.log&quot;</Arguments>"#), "{x}");
        assert!(x.contains(r"<UserId>PC\Jo Smith</UserId>"));
        assert_eq!(x.matches("<UserId>").count(), 2, "trigger and principal: this user only");
        for want in ["<LogonType>InteractiveToken</LogonType>", "<RunLevel>LeastPrivilege</RunLevel>", "<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>",
            "<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>", "<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>",
            r"<WorkingDirectory>C:\Users\Jo Smith</WorkingDirectory>", r#"<?xml version="1.0" encoding="UTF-16"?>"#] {
            assert!(x.contains(want), "{want}");
        }
        let mut bad = p.clone();
        bad.args[2] = r"C:\%USERPROFILE%\cfg".into();
        assert!(task_xml(&bad, "me", r"C:\Windows\System32\conhost.exe").unwrap_err().contains('%'));
        let b = utf16le("<a/>");
        assert_eq!(&b[..4], &[0xFF, 0xFE, b'<', 0]);
    }

    #[test]
    fn desktop_tip_when_the_manager_lacks_it() {
        let m = |p: &[(&str, &str)]| p.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<std::collections::BTreeMap<_, _>>();
        let tip = desktop_tip(&m(&[("DISPLAY", ":0"), ("XAUTHORITY", "/run/a")]), "HOME=/h\n").unwrap();
        assert!(tip.ends_with("systemctl --user import-environment DISPLAY XAUTHORITY (your desktop may do this at login)"), "{tip}");
        assert_eq!(desktop_tip(&m(&[("DISPLAY", ":0")]), "DISPLAY=:0\n"), None, "it knows");
        assert_eq!(desktop_tip(&m(&[("HOME", "/h")]), ""), None, "no desktop here either (ssh)");
    }

    #[test]
    fn big_logs_move_aside() {
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("crowmark.log");
        std::fs::write(&log, b"0123456789").unwrap();
        rotate(&log, 100);
        assert!(log.exists() && !d.path().join("crowmark.log.1").exists());
        rotate(&log, 5);
        assert!(!log.exists());
        assert_eq!(std::fs::read(d.path().join("crowmark.log.1")).unwrap(), b"0123456789");
    }
}
