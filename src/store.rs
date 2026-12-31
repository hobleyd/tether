//! Sessions on disk, so they can be restored after a reboot, and what to do
//! about the programs that were running in them.

use crate::paths;
use crate::process;
use crate::proto::SessionId;
use crate::screen::{Size, TermInfo};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Saved {
    pub name: String,
    pub command: String,
    pub cwd: String,
    pub size: Size,
    pub env: Vec<(String, String)>,
    pub term: TermInfo,
    pub exited: Option<i32>,
    /// What was in the foreground, if not the shell itself.
    pub running: Option<Running>,
    /// Where this instance's output offsets started.
    pub log_start: u64,
    #[serde(default)]
    pub unread: bool,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Running {
    Claude {
        conversation: String,
        /// Options worth keeping, such as `--model`.
        args: Vec<String>,
    },
    Program(Vec<String>),
}

/// Text to give a restored shell.
#[derive(Debug, PartialEq)]
pub struct Typed {
    pub text: String,
    /// Press Enter too, rather than leave it for the user to decide.
    pub run: bool,
}

fn dir() -> Result<PathBuf> {
    let d = paths::state_dir()?.join("sessions");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&d)?;
    Ok(d)
}

fn file(id: SessionId, kind: &str) -> Result<PathBuf> {
    Ok(dir()?.join(format!("{id:016x}.{kind}")))
}

/// Replace a file such that a crash leaves either the old or the new one.
fn write(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    fs::rename(&tmp, path).with_context(|| path.display().to_string())
}

pub fn save(id: SessionId, s: &Saved) -> Result<()> {
    write(&file(id, "json")?, &serde_json::to_vec_pretty(s)?)
}

pub fn save_screen(id: SessionId, data: &[u8]) -> Result<()> {
    write(&file(id, "screen")?, data)
}

pub fn delete(id: SessionId) {
    for kind in ["json", "screen"] {
        if let Ok(p) = file(id, kind) {
            let _ = fs::remove_file(p);
        }
    }
}

pub fn delete_all() -> Result<()> {
    Ok(fs::remove_dir_all(dir()?)?)
}

/// Every saved session with its scrollback.
pub fn load() -> Result<Vec<(SessionId, Saved, Vec<u8>)>> {
    let mut all = vec![];
    for entry in fs::read_dir(dir()?)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let id = path.file_stem().and_then(|s| SessionId::from_str_radix(s.to_str()?, 16).ok());
        let saved =
            fs::read(&path).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice(&b)?));
        match (id, saved) {
            (Some(id), Ok(s)) => {
                let screen = fs::read(path.with_extension("screen")).unwrap_or_default();
                all.push((id, s, screen));
            }
            (_, Err(e)) => eprintln!("cannot restore {}: {e:#}", path.display()),
            _ => {}
        }
    }
    Ok(all)
}

/// Identify the program in the foreground, and the directory to restore.
pub fn observe(shell: i32, foreground: Option<i32>) -> (Option<PathBuf>, Option<Running>) {
    let cwd = process::cwd(shell);
    let Some(fg) = foreground.filter(|&p| p > 1 && p != shell) else { return (cwd, None) };
    let Some(argv) = process::argv(fg) else { return (cwd, None) };
    match claude_record(fg) {
        // Conversations belong to a directory and can only be resumed there.
        Some(c) => (
            Some(c.cwd.into()),
            Some(Running::Claude { conversation: c.session_id, args: claude_args(&argv) }),
        ),
        // The very command that is stopping the daemon must not be offered again.
        None if is_shutdown(&argv) => (cwd, None),
        None => (cwd, Some(Running::Program(argv))),
    }
}

fn is_shutdown(argv: &[String]) -> bool {
    matches!(argv, [program, command, ..] if command == "shutdown"
        && Path::new(program).file_name().is_some_and(|n| n == "tether"))
}

/// Claude Code describes each of its processes in a file named after its pid.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeRecord {
    pid: i32,
    session_id: String,
    cwd: String,
    #[serde(default)]
    kind: String,
}

fn claude_dir() -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR") {
        Some(d) => d.into(),
        None => Path::new(&paths::account().home).join(".claude"),
    }
}

fn claude_record(pid: i32) -> Option<ClaudeRecord> {
    let raw = fs::read(claude_dir().join(format!("sessions/{pid}.json"))).ok()?;
    let r: ClaudeRecord = serde_json::from_slice(&raw).ok()?;
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    // `claude -p` and the like would do their work again.
    (r.pid == pid && r.kind == "interactive" && plain(&r.session_id)).then_some(r)
}

/// Keep only options known to be about how Claude runs. Anything else could be
/// the first prompt, which must not be sent again.
fn claude_args(argv: &[String]) -> Vec<String> {
    const FLAGS: &[&str] = &[
        "--dangerously-skip-permissions",
        "--allow-dangerously-skip-permissions",
        "--chrome",
        "--no-chrome",
    ];
    const VALUES: &[&str] = &["--model", "--permission-mode", "--effort", "--agent", "--settings"];
    let mut keep = vec![];
    let mut it = argv.iter().skip(1);
    while let Some(a) = it.next() {
        if a == "--" {
            break;
        }
        if FLAGS.contains(&a.as_str()) || a.split_once('=').is_some_and(|(k, _)| VALUES.contains(&k)) {
            keep.push(a.clone());
        } else if VALUES.contains(&a.as_str())
            && let Some(v) = it.next()
        {
            keep.extend([a.clone(), v.clone()]);
        }
    }
    keep
}

/// How to bring back what was running.
pub fn resume(running: &Running) -> Option<Typed> {
    let (argv, run) = match running {
        Running::Claude { conversation, args } => {
            let mut argv = vec!["claude".to_owned()];
            argv.extend(args.iter().cloned());
            // One that never got a message was not saved by Claude.
            if has_transcript(conversation) {
                argv.extend(["--resume".to_owned(), conversation.clone()]);
            }
            (argv, true)
        }
        // Running it again might not be safe, so only offer it.
        Running::Program(argv) => (argv.clone(), false),
    };
    let text = argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ");
    (text.len() < 1000 && !text.chars().any(char::is_control)).then_some(Typed { text, run })
}

fn has_transcript(conversation: &str) -> bool {
    let name = format!("{conversation}.jsonl");
    fs::read_dir(claude_dir().join("projects"))
        .is_ok_and(|mut d| d.any(|p| p.is_ok_and(|p| p.path().join(&name).exists())))
}

/// Quote for a POSIX shell. (fish agrees unless there is a backslash.)
fn quote(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn claude_prompts_are_not_repeated() {
        let argv = v(&["claude", "--model", "opus", "--resume", "old", "delete everything", "--effort=high"]);
        assert_eq!(claude_args(&argv), ["--model", "opus", "--effort=high"]);
        let argv = v(&["claude", "--dangerously-skip-permissions", "--", "--model", "x"]);
        assert_eq!(claude_args(&argv), ["--dangerously-skip-permissions"]);
    }

    #[test]
    fn other_programs_are_offered_but_not_run() {
        let r = resume(&Running::Program(v(&["vim", "my file", "it's"]))).unwrap();
        assert_eq!(r, Typed { text: r"vim 'my file' 'it'\''s'".into(), run: false });
        assert!(resume(&Running::Program(v(&["sh", "-c", "a\nb"]))).is_none());
    }

    #[test]
    fn stopping_the_daemon_is_not_offered_again() {
        assert!(is_shutdown(&v(&["tether", "shutdown"])));
        assert!(is_shutdown(&v(&["/usr/local/bin/tether", "shutdown"])));
        assert!(!is_shutdown(&v(&["tether", "attach", "shutdown"])));
        assert!(!is_shutdown(&v(&["shutdown", "now"])));
    }
}
