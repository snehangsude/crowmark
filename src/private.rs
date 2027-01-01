//! Files and folders only you can read. On Unix that's 0600/0700; on Windows
//! files under your user profile are already private to you (NTFS ACLs), so
//! these are no-ops there.

use std::io::Write;
use std::path::Path;

/// Create (or replace) a file only you can read and write.
pub fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc_nofollow());
    }
    let mut f = o.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    restrict_open(&f);
    f.write_all(bytes).map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(unix)]
fn libc_nofollow() -> i32 {
    // O_NOFOLLOW: never write through a symlink planted at `path`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    { 0o400000 }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
    { 0x0100 }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "openbsd", target_os = "netbsd")))]
    { 0 }
}

/// Make a file that is open readable only by you: on the file itself
/// (fchmod), not by its name, which could be made to point elsewhere
/// between the open and the change.
pub fn restrict_open(f: &std::fs::File) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = f;
}

/// Make an existing file readable only by you. By name: for files in
/// folders only you write (the data folder). Never through a symlink.
pub fn restrict(path: &Path) {
    if std::fs::symlink_metadata(path).map(|m| m.file_type().is_symlink()).unwrap_or(true) {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Create a folder (and its parents) that only you can open.
pub fn dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|e| format!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Make the data folder and the files in it private (0700 / 0600): ones an
/// older version, a restore or a copy left readable by others. Only its own
/// files: symlinks are left alone, and folders in it only lose others'
/// access (their files keep their own modes).
pub fn tighten_dir(path: &Path) -> Result<(), String> {
    dir(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let entries = std::fs::read_dir(path).map_err(|e| format!("{}: {e}", path.display()))?;
        for e in entries.flatten() {
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            let mode = m.permissions().mode() & 0o777;
            if m.is_file() && mode & 0o077 != 0 {
                let _ = std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(mode & 0o700));
            } else if m.is_dir() && mode & 0o077 != 0 {
                let _ = std::fs::set_permissions(e.path(), std::fs::Permissions::from_mode(mode & 0o700));
            }
        }
    }
    Ok(())
}

/// Open (or create) a file for appending, only you can read it.
pub fn append(path: &Path) -> Result<std::fs::File, String> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc_nofollow());
    }
    let f = o.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    restrict_open(&f);
    Ok(f)
}

/// True if others can read the file (Unix only).
pub fn is_loose(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).map(|m| m.permissions().mode() & 0o077 != 0).unwrap_or(false)
    }
    #[cfg(not(unix))]
    { let _ = path; false }
}

/// No symlink anywhere from `base` down to `path` (both included, if they exist).
pub fn no_symlinks(base: &Path, path: &Path) -> Result<(), String> {
    let rel = path.strip_prefix(base).map_err(|_| format!("{} is outside {}", path.display(), base.display()))?;
    let mut cur = base.to_path_buf();
    for c in std::iter::once(None).chain(rel.components().map(Some)) {
        if let Some(c) = c {
            match c {
                std::path::Component::Normal(n) => cur.push(n),
                _ => return Err(format!("unexpected path part in {}", path.display())),
            }
        }
        if let Ok(m) = std::fs::symlink_metadata(&cur) {
            if m.file_type().is_symlink() {
                return Err(format!("{} is a symlink; not writing through it", cur.display()));
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn private_and_no_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t");
        write(&f, b"x").unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(is_loose(&f));
        let target = d.path().join("target");
        std::fs::write(&target, "keep").unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write(&link, b"evil").is_err(), "O_NOFOLLOW");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
        assert!(no_symlinks(d.path(), &link).is_err());
        std::os::unix::fs::symlink(d.path(), d.path().join("dirlink")).unwrap();
        assert!(no_symlinks(d.path(), &d.path().join("dirlink/x")).is_err());
        assert!(no_symlinks(d.path(), &d.path().join("a/b")).is_ok());
        dir(&d.path().join("p/q")).unwrap();
        assert_eq!(std::fs::metadata(d.path().join("p/q")).unwrap().permissions().mode() & 0o777, 0o700);
    }
}
