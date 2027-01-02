//! What a process is running and where.

use std::path::PathBuf;

#[cfg(target_os = "linux")]
pub fn cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "linux")]
pub fn argv(pid: i32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let raw = raw.strip_suffix(b"\0").unwrap_or(&raw);
    if raw.is_empty() {
        return None;
    }
    raw.split(|&b| b == 0).map(|a| String::from_utf8(a.to_vec()).ok()).collect()
}

#[cfg(target_os = "macos")]
pub fn cwd(pid: i32) -> Option<PathBuf> {
    // SAFETY: the kernel writes at most `size` bytes into `info`, a plain C
    // struct for which all zeroes is valid.
    let path = unsafe {
        let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
        let size = size_of_val(&info) as i32;
        let p = (&raw mut info).cast();
        if libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, p, size) != size {
            return None;
        }
        let raw = &info.pvi_cdir.vip_path;
        std::slice::from_raw_parts(raw.as_ptr().cast::<u8>(), size_of_val(raw)).to_vec()
    };
    let end = path.iter().position(|&b| b == 0)?;
    (end > 0).then(|| String::from_utf8(path[..end].to_vec()).ok().map(PathBuf::from))?
}

#[cfg(target_os = "macos")]
pub fn argv(pid: i32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut buf = vec![0u8; 1024 * 1024];
    let mut len = buf.len();
    // SAFETY: `len` is the size of `buf`; the kernel updates it to what it wrote.
    let r = unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
    };
    if r != 0 {
        return None;
    }
    // Argument count, executable path, padding, then the arguments.
    let (count, rest) = buf.get(..len)?.split_first_chunk::<4>()?;
    let rest = &rest[rest.iter().position(|&b| b == 0)?..];
    let rest = &rest[rest.iter().position(|&b| b != 0)?..];
    let count = i32::from_ne_bytes(*count).try_into().ok()?;
    let args: Option<Vec<_>> =
        rest.split(|&b| b == 0).take(count).map(|a| String::from_utf8(a.to_vec()).ok()).collect();
    args.filter(|a| !a.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_another_process() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let mut c = std::process::Command::new("sleep").arg("30").current_dir(&dir).spawn().unwrap();
        let pid = c.id() as i32;
        // Linux fills these in slightly after the program has started, and until
        // then they can come and go.
        for _ in 0..100 {
            if argv(pid).is_some_and(|a| a == ["sleep", "30"]) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(cwd(pid).unwrap(), dir);
        assert_eq!(argv(pid).unwrap(), ["sleep", "30"]);
        c.kill().unwrap();
        c.wait().unwrap();
        assert!(cwd(pid).is_none() && argv(pid).is_none());
    }
}
