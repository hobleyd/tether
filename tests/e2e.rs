//! Drives the real binary in a pseudo-terminal. "SSH" is a script that runs the
//! remote command locally, so tests can cut or freeze the connection at will.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Config;
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_tether");

struct Dim;
impl Dimensions for Dim {
    fn total_lines(&self) -> usize {
        24
    }
    fn screen_lines(&self) -> usize {
        24
    }
    fn columns(&self) -> usize {
        80
    }
}

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> World {
        let dir = tempfile::Builder::new().prefix("tth").tempdir().unwrap();
        let w = World { dir };
        let ssh = w.path("ssh");
        // Records its pid, prints a banner like some login scripts, then runs
        // the last argument as sshd would.
        let script = format!(
            "#!/bin/sh\necho $$ >> {}\necho 'Welcome! \x1b[1mbanner\x1b[0m'\nfor a; do :; done\nexec sh -c \"$a\"\n",
            w.path("pids").display()
        );
        std::fs::write(&ssh, script).unwrap();
        Command::new("chmod").arg("+x").arg(&ssh).status().unwrap();
        std::fs::write(
            w.path("config.toml"),
            format!("ssh = {ssh:?}\n[[server]]\nname = \"far\"\nssh = \"me@far\"\nremote_path = {BIN:?}\n"),
        )
        .unwrap();
        w
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .env("TETHER_STATE_DIR", self.path("state"))
            .env("TETHER_CONFIG", self.path("config.toml"))
            .env_remove("TETHER_SESSION")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.run(args);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }

    fn terminal(&self, args: &[&str]) -> Terminal {
        let size = PtySize { rows: 24, cols: 80, pixel_width: 0, pixel_height: 0 };
        let pty = native_pty_system().openpty(size).unwrap();
        let mut cmd = CommandBuilder::new(BIN);
        cmd.args(args);
        cmd.env("TETHER_STATE_DIR", self.path("state"));
        cmd.env("TETHER_CONFIG", self.path("config.toml"));
        cmd.env("TERM", "xterm-256color");
        cmd.env_remove("TETHER_SESSION");
        // Lets a server without `remote_path` find the binary under test.
        let bin_dir = PathBuf::from(BIN).parent().unwrap().display().to_string();
        cmd.env("PATH", format!("{bin_dir}:{}", std::env::var("PATH").unwrap()));
        let child = pty.slave.spawn_command(cmd).unwrap();
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().unwrap();
        let mut writer = pty.master.take_writer().unwrap();
        // Answer the startup probe as a terminal would.
        writer.write_all(b"\x1b[?62c").unwrap();
        let config = Config { scrolling_history: 100_000, ..Config::default() };
        let term = Arc::new(Mutex::new(Term::new(config, &Dim, VoidListener)));
        let t = term.clone();
        std::thread::spawn(move || {
            let mut parser = Processor::<StdSyncHandler>::new();
            let mut buf = [0; 65536];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                parser.advance(&mut *t.lock().unwrap(), &buf[..n]);
            }
        });
        Terminal { term, writer, child, _master: pty.master }
    }

    /// Connections made so far, most recent last.
    fn pids(&self) -> Vec<i32> {
        let s = std::fs::read_to_string(self.path("pids")).unwrap_or_default();
        s.lines().filter_map(|l| l.parse().ok()).collect()
    }

    fn signal_last(&self, sig: i32) {
        unsafe { libc::kill(*self.pids().last().unwrap(), sig) };
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.run(&["shutdown"]);
    }
}

struct Terminal {
    term: Arc<Mutex<Term<VoidListener>>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
}

impl Terminal {
    fn send(&mut self, s: &str) {
        self.writer.write_all(s.as_bytes()).unwrap();
    }

    /// Every line of scrollback and screen.
    fn lines(&self) -> Vec<String> {
        let t = self.term.lock().unwrap();
        let g = t.grid();
        (-(g.history_size() as i32)..24)
            .map(|l| {
                let s: String = (0..80).map(|c| g[Line(l)][Column(c)].c).collect();
                s.trim_end().to_owned()
            })
            .collect()
    }

    fn wait(&self, what: &str, secs: u64, f: impl Fn(&[String]) -> bool) {
        let start = Instant::now();
        while !f(&self.lines()) {
            if start.elapsed() > Duration::from_secs(secs) {
                let l = self.lines();
                panic!("timed out waiting for {what}; screen:\n{}", l[l.len() - 24..].join("\n"));
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn wait_text(&self, text: &str) {
        self.wait(text, 25, |l| l.iter().any(|l| l.contains(text)));
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// The numbers printed as `n<number>`, in order.
fn numbers(lines: &[String]) -> Vec<u32> {
    lines.iter().filter_map(|l| l.strip_prefix('n')?.parse().ok()).collect()
}

#[test]
fn output_survives_repeated_drops_exactly_once() {
    let w = World::new();
    w.ok(&["new", "far", "-d", "-n", "out"]);
    let mut t = w.terminal(&["attach", "far:out"]);
    sleep(1000);
    t.send("clear; for i in $(seq 1 3000); do echo n$i; [ $((i % 10)) = 0 ] && sleep 0.02; done; echo fin''ished\r");
    for _ in 0..6 {
        sleep(700);
        w.signal_last(libc::SIGKILL);
    }
    t.wait_text("finished");
    sleep(300);
    let got = numbers(&t.lines());
    assert_eq!(got, (1..=3000).collect::<Vec<_>>());
    assert!(w.pids().len() >= 7, "the connection was not actually cut");
}

#[test]
fn input_survives_repeated_drops_exactly_once() {
    let w = World::new();
    w.ok(&["new", "far", "-d", "-n", "in"]);
    let mut t = w.terminal(&["attach", "far:in"]);
    sleep(1000);
    let file = w.path("typed");
    t.send(&format!("cat > {}; echo fin''ished\r", file.display()));
    sleep(500);
    let mut want = String::new();
    for i in 0..400 {
        let line = format!("line {i}\n");
        t.send(&line.replace('\n', "\r"));
        want.push_str(&line);
        if i % 60 == 30 {
            w.signal_last(libc::SIGKILL);
        }
        sleep(10);
    }
    t.send("\x04");
    t.wait_text("finished");
    assert_eq!(std::fs::read_to_string(file).unwrap(), want);
}

/// A frozen link gives no error, only silence, like lost Wi-Fi.
#[test]
fn recovers_from_a_silent_link() {
    let w = World::new();
    w.ok(&["new", "far", "-d", "-n", "quiet"]);
    let mut t = w.terminal(&["attach", "far:quiet"]);
    sleep(1000);
    t.send("clear; echo n1; sleep 3; echo n2; sleep 12; echo n3\r");
    t.wait("first output", 10, |l| numbers(l) == [1]);
    w.signal_last(libc::SIGSTOP);
    let frozen = *w.pids().last().unwrap();
    t.send("echo typed-while-''frozen\r");
    t.wait_text("reconnecting to far");
    t.wait("everything to arrive", 25, |l| {
        numbers(l) == [1, 2, 3] && l.iter().any(|l| l == "typed-while-frozen")
    });
    assert!(!t.lines().iter().any(|l| l.contains("reconnecting")), "notice was left behind");
    unsafe { libc::kill(frozen, libc::SIGKILL) };
}

#[test]
fn a_new_client_gets_screen_and_scrollback() {
    let w = World::new();
    w.ok(&["new", "-d", "-n", "back"]);
    let mut t = w.terminal(&["attach", "back"]);
    sleep(700);
    t.send("clear; for i in $(seq 1 500); do echo n$i; done\r");
    t.wait("output", 10, |l| numbers(l).len() == 500);
    drop(t);
    let t = w.terminal(&["attach", "back"]);
    t.wait("history", 10, |l| numbers(l) == (1..=500).collect::<Vec<_>>());
}

#[test]
fn output_of_a_program_that_ended_unattended_is_kept() {
    let w = World::new();
    w.ok(&["new", "-d", "-n", "brief", "-r", "echo last-''words; exit 3"]);
    let start = Instant::now();
    while !w.ok(&["ls"]).contains("ended (3)") {
        assert!(start.elapsed() < Duration::from_secs(10), "never ended");
        sleep(100);
    }
    let mut t = w.terminal(&["attach", "brief"]);
    t.wait_text("session ended (exit code 3)");
    t.wait_text("last-words");
    t.send(" ");
    t.wait_text("[session ended]");
    assert!(!w.ok(&["ls"]).contains("brief"));
}

#[test]
fn list_create_rename_and_end_from_the_picker() {
    let w = World::new();
    let mut t = w.terminal(&[]);
    t.wait_text("me@far");
    t.wait("both servers online", 15, |l| l.iter().filter(|l| l.contains("●")).count() == 2);
    t.send("j\r"); // New session on "far".
    t.wait_text("New session on far");
    t.send("first\r");
    sleep(1500);
    t.send("echo $TETHER_SESSION_NAME-ok\r");
    t.wait_text("first-ok");

    // Rename from inside, then go back to the list.
    t.send("\x1cr");
    t.wait_text("rename session: first");
    t.send("\x15api work\r");
    sleep(500);
    t.send("\x1cd");
    t.wait_text("enter attach");
    assert!(w.ok(&["ls", "far"]).contains("far:api work"));

    // Rename from the list.
    t.send("r");
    t.wait_text("Rename session");
    t.send(" 2\r");
    t.wait_text("api work 2");

    // Attach again and leave by ending the shell.
    t.send("\r");
    sleep(1000);
    t.send("exit\r");
    t.wait_text("ended");
    assert!(!w.ok(&["ls", "far"]).contains("api work"));
    t.send("q");
    sleep(500);
    assert!(t.child.try_wait().unwrap().is_some(), "q did not quit");
}

#[test]
fn servers_can_be_added_and_removed_in_the_picker() {
    let w = World::new();
    let mut t = w.terminal(&[]);
    t.wait_text("me@far");
    t.send("a");
    t.wait_text("Add server");
    t.send("-oProxyCommand=x\r");
    t.wait_text("SSH destination must look like");
    t.send("\x15you@near\t\t2200\r");
    t.wait_text("you@near");
    t.wait("it to connect", 15, |l| l.iter().any(|l| l.contains("● near")));
    let config = std::fs::read_to_string(w.path("config.toml")).unwrap();
    assert!(config.contains("you@near") && config.contains("2200") && config.contains("me@far"));
    t.send("D");
    t.wait_text("Remove near");
    t.send("y");
    t.wait("it to go", 10, |l| !l.iter().any(|l| l.contains("you@near")));
    assert!(!std::fs::read_to_string(w.path("config.toml")).unwrap().contains("near"));
}

#[test]
fn names_are_unique_and_errors_are_reported() {
    let w = World::new();
    assert_eq!(w.ok(&["new", "-d", "-n", "a"]), "local:a\n");
    assert!(!w.run(&["new", "-d", "-n", "a"]).status.success());
    assert_eq!(w.ok(&["new", "-d"]), "local:shell\n");
    assert_eq!(w.ok(&["new", "-d"]), "local:shell-2\n");
    assert!(!w.run(&["rename", "shell", "a"]).status.success());
    w.ok(&["rename", "shell", "b"]);
    w.ok(&["kill", "b"]);
    let list = w.ok(&["ls"]);
    assert!(list.contains("local:a") && list.contains("far:a") && !list.contains(":b"));
    assert!(!w.run(&["attach", "nope"]).status.success());
    assert!(!w.run(&["new", "-d", "-C", "/no/such/dir"]).status.success());
}
