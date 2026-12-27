//! Private directories and files.

use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| account().home.into())
}

/// Holds the daemon's socket, lock and log. Not `$XDG_RUNTIME_DIR`: that is
/// deleted at logout, and sessions must outlive the login that made them.
pub fn state_dir() -> Result<PathBuf> {
    let dir = match std::env::var_os("TETHER_STATE_DIR") {
        Some(d) => d.into(),
        None => home().join(".local/state/tether"),
    };
    private_dir(&dir)?;
    Ok(dir)
}

pub fn socket() -> Result<PathBuf> {
    let p = state_dir()?.join("daemon.sock");
    if p.as_os_str().len() > 100 {
        bail!("socket path is too long: {} (set TETHER_STATE_DIR to a shorter one)", p.display());
    }
    Ok(p)
}

pub fn config_file() -> PathBuf {
    match std::env::var_os("TETHER_CONFIG") {
        Some(f) => f.into(),
        None => home().join(".config/tether/config.toml"),
    }
}

/// Create `dir` for this user only, and refuse one that anyone else controls.
fn private_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != uid() {
        bail!("{} must be a directory you own", dir.display());
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn uid() -> u32 {
    // SAFETY: always succeeds.
    unsafe { libc::getuid() }
}

pub struct Account {
    pub name: String,
    pub home: String,
    pub shell: String,
}

/// The account database entry of the current user.
pub fn account() -> Account {
    let text = |p: *const libc::c_char| {
        // SAFETY: non-null fields of a passwd entry are C strings.
        (!p.is_null()).then(|| unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned())
    };
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: all pointers are valid for the call, and `buf` outlives `pw`.
    unsafe {
        let mut pw: libc::passwd = std::mem::zeroed();
        let mut found = std::ptr::null_mut();
        libc::getpwuid_r(uid(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found);
        let get = |p| if found.is_null() { None } else { text(p) };
        Account {
            name: get(pw.pw_name).unwrap_or_default(),
            home: get(pw.pw_dir).unwrap_or_else(|| "/".into()),
            shell: get(pw.pw_shell).filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into()),
        }
    }
}

pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the length leaves room for the terminating NUL.
    unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
    let end = buf.iter().position(|&b| b == 0).unwrap_or(0);
    let name = String::from_utf8_lossy(&buf[..end]).into_owned();
    name.split('.').next().unwrap_or_default().to_owned()
}
