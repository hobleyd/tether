//! Drives the real binary in a pseudo-terminal. "SSH" is a script that runs the
//! remote command locally, so tests can cut or freeze the connection at will.

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Config;
use alacritty_terminal::term::cell::Flags;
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
            .env("CLAUDE_CONFIG_DIR", self.path("claude-home"))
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
        cmd.env("CLAUDE_CONFIG_DIR", self.path("claude-home"));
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

    /// The pid of the daemon, by asking what holds its socket.
    fn daemon(&self) -> i32 {
        let o = Command::new("lsof").arg("-t").arg(self.path("state/daemon.lock")).output().unwrap();
        String::from_utf8(o.stdout).unwrap().trim().parse().expect("no single daemon")
    }

    /// Stop the daemon as a reboot would. The next command starts a new one.
    fn reboot(&self, sig: i32) {
        let pid = self.daemon();
        unsafe { libc::kill(pid, sig) };
        let start = Instant::now();
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(start.elapsed() < Duration::from_secs(8), "the daemon did not stop");
            sleep(50);
        }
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
    // Slow machines take 0.1 s for each of the 300 sleeps.
    t.wait("finished", 90, |l| l.iter().any(|l| l == "finished"));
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
fn sessions_come_back_after_a_reboot() {
    let w = World::new();
    let dir = std::fs::canonicalize(w.dir.path()).unwrap().join("work dir");
    std::fs::create_dir(&dir).unwrap();
    w.ok(&["new", "-d", "-n", "one"]);
    w.ok(&["new", "-d", "-n", "gone"]);
    w.ok(&["new", "-d", "-n", "done", "-r", "echo last-''words; exit 3"]);
    let mut t = w.terminal(&["attach", "one"]);
    sleep(1000);
    t.send(&format!("cd '{}'; clear; for i in $(seq 1 200); do echo n$i; done\r", dir.display()));
    t.wait("output", 10, |l| numbers(l).len() == 200);
    // Left running: must be offered again, not run.
    t.send("sh -c 'echo ran >> ran; sleep 1000'\r");
    sleep(500);
    w.ok(&["rename", "one", "renamed"]);
    w.ok(&["kill", "gone"]);
    // Past the time in which an exit could be part of the shutdown, and at
    // least one save, which notes the running program.
    sleep(11_000);
    w.reboot(libc::SIGTERM);

    // The attached client finds the restored session by itself.
    t.wait_text("restored after a restart");
    t.wait("the scrollback", 10, |l| numbers(l) == (1..=200).collect::<Vec<_>>());
    t.wait("the offer", 15, |l| {
        // A long host name or directory in the prompt wraps the command.
        let after = l.iter().rposition(|l| l.contains("restored")).map_or(0, |i| i + 1);
        l[after..].concat().replace(' ', "").contains("sleep1000")
    });
    sleep(500);
    assert_eq!(std::fs::read_to_string(dir.join("ran")).unwrap(), "ran\n", "it was run again");
    t.send("\x03");
    // Linux drops input that arrives together with an interrupt.
    sleep(300);
    t.send("pwd | sed s/^/in:/\r");
    t.wait_text(&format!("in:{}", dir.display()).chars().take(79).collect::<String>());

    let list = w.ok(&["ls", "local"]);
    assert!(list.contains("local:renamed") && list.contains("local:done\tended (3)"), "{list}");
    assert!(!list.contains("gone"));
    let t = w.terminal(&["attach", "done"]);
    t.wait_text("last-words");
    drop(t);

    // A crash or power cut gives no warning at all.
    w.reboot(libc::SIGKILL);
    assert!(w.ok(&["ls", "local"]).contains("local:renamed"));
}

/// `tether shutdown`, and the signals of a system that is going down.
#[test]
fn sessions_come_back_after_every_kind_of_shutdown() {
    let w = World::new();
    w.ok(&["new", "-d", "-n", "one"]);
    let mut t = w.terminal(&["attach", "one"]);
    sleep(1000);
    // Later than the first save, and well before the next one of the screen.
    sleep(6000);
    t.send("echo kept-''1; sleep 1234\r");
    t.wait_text("kept-1");
    drop(t);
    let pid = w.daemon();
    w.ok(&["shutdown"]);
    assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "returned before the daemon had stopped");
    assert!(!w.path("state/daemon.sock").exists());
    // With no daemon there is nothing to do, least of all to start one.
    assert!(w.ok(&["shutdown"]).contains("not running"));
    assert!(!w.path("state/daemon.sock").exists());

    let offered = |t: &Terminal| {
        t.wait("the offer", 15, |l| {
            let after = l.iter().rposition(|l| l.contains("restored")).map_or(0, |i| i + 1);
            l[after..].concat().replace(' ', "").contains("sleep1234")
        });
    };
    let t = w.terminal(&["attach", "one"]);
    t.wait_text("kept-1");
    offered(&t);
    drop(t);

    // Again before anybody dealt with the offer, once it was looked at and saved.
    sleep(6000);
    w.reboot(libc::SIGHUP);
    // And again at once, before the shell even has its prompt.
    w.ok(&["ls", "local"]);
    w.reboot(libc::SIGTERM);
    let mut t = w.terminal(&["attach", "one"]);
    t.wait_text("kept-1");
    offered(&t);

    // Declined, so not offered another time.
    t.send("\x03");
    sleep(300);
    t.send("echo declined\r");
    t.wait_text("declined");
    sleep(6000);
    drop(t);
    w.ok(&["shutdown"]);
    let t = w.terminal(&["attach", "one"]);
    t.wait_text("declined");
    sleep(3000);
    let l = t.lines();
    let after = l.iter().rposition(|l| l.contains("restored")).unwrap();
    assert!(!l[after..].concat().contains("sleep"), "{l:?}");
    drop(t);

    // Ending a session is what makes it go away.
    w.ok(&["kill", "one"]);
    w.ok(&["shutdown"]);
    assert_eq!(w.ok(&["ls", "local"]), "");
}

/// Stands in for Claude Code, which records its conversation per process.
#[test]
fn claude_conversations_are_resumed() {
    let w = World::new();
    let claude = w.path("claude-home");
    std::fs::create_dir_all(claude.join("sessions")).unwrap();
    std::fs::create_dir_all(claude.join("projects/p")).unwrap();
    std::fs::write(claude.join("projects/p/conv-1.jsonl"), "").unwrap();
    let bin = w.path("claude");
    std::fs::write(
        &bin,
        format!(
            r#"#!/bin/sh
echo "claude-args[$*]"
echo "{{\"pid\":$$,\"sessionId\":\"conv-1\",\"cwd\":\"$PWD\",\"kind\":\"interactive\"}}" > {}/sessions/$$.json
trap 'exit 0' HUP TERM
while :; do sleep 0.2; done
"#,
            claude.display()
        ),
    )
    .unwrap();
    Command::new("chmod").arg("+x").arg(&bin).status().unwrap();
    // Tests cannot change the login shell's PATH, so define a function.
    let define = format!("claude() {{ {} \"$@\"; }}", bin.display());
    w.ok(&["new", "-d", "-n", "c", "-C", w.dir.path().to_str().unwrap()]);
    let mut t = w.terminal(&["attach", "c"]);
    sleep(1000);
    t.send(&format!("{define}\r"));
    sleep(300);
    t.send("claude --model opus 'first prompt'\r");
    t.wait_text("claude-args[--model opus first prompt]");
    sleep(6000);
    w.reboot(libc::SIGTERM);
    // Typed for Claude while the server is away; must not reach the new shell.
    t.send("touch oops\r");
    t.wait_text("what you typed meanwhile was not sent");
    t.send(" ");
    t.wait_text("claude --model opus --resume conv-1");
    sleep(1000);
    assert!(!w.path("oops").exists(), "queued input reached the new shell");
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
fn unread_output_stands_out_in_the_picker() {
    let w = World::new();
    // Whether the name, which is followed by its directory, is bold.
    let bold = |t: &Terminal, name: &str| {
        let row = t.lines().iter().rposition(|l| l.trim_start().starts_with(name)).expect("not in the list");
        let term = t.term.lock().unwrap();
        let g = term.grid();
        let line = Line(row as i32 - g.history_size() as i32);
        (0..80)
            .find(|&c| g[line][Column(c)].c != ' ')
            .is_some_and(|c| g[line][Column(c)].flags.contains(Flags::BOLD_ITALIC))
    };
    let until = |t: &Terminal, name: &str, want: bool| {
        let start = Instant::now();
        while bold(t, name) != want {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "{name}: bold is not {want}:\n{}",
                t.lines().join("\n")
            );
            sleep(50);
        }
    };
    w.ok(&["new", "-d", "-n", "alpha"]);
    w.ok(&["new", "-d", "-n", "beta"]);
    sleep(1000);
    let mut t = w.terminal(&[]);
    t.wait_text("beta");
    // Never looked at, and their prompts are output.
    until(&t, "alpha", true);
    until(&t, "beta", true);

    // Look at the first one, and leave something to happen later.
    t.send("gj\r");
    sleep(1500);
    t.send(
        "clear; sleep 4; printf check''ing; sleep 3; printf '\\r\\033[K'; sleep 3; echo later; sleep 1000\r",
    );
    sleep(500);
    t.send("\x1cd");
    t.wait_text("enter attach");
    // Selected, but read.
    until(&t, "alpha", false);
    assert!(bold(&t, "beta"));
    // Something that comes and goes leaves nothing to read.
    until(&t, "alpha", true);
    until(&t, "alpha", false);
    until(&t, "alpha", true);

    // Read once it is attached again.
    t.send("\r");
    // The command typed above, which contains the word, may still be in the
    // scrollback, and leaving too early would not count as reading.
    t.wait("the session", 25, |l| l.iter().any(|l| l == "later"));
    t.send("\x1cd");
    t.wait_text("enter attach");
    until(&t, "alpha", false);

    // A restart makes nothing new to read, nor forgets what there was.
    let old = w.daemon();
    w.ok(&["shutdown"]);
    sleep(8000);
    assert_ne!(w.daemon(), old);
    t.wait_text("enter attach");
    assert!(!bold(&t, "alpha") && bold(&t, "beta"));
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
    // The list leaves the screen while the action is carried out, so wait for
    // it to come back without the server.
    t.wait("it to go", 10, |l| {
        l.iter().any(|l| l.contains("me@far")) && !l.iter().any(|l| l.contains("you@near"))
    });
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
    // A missing directory is created, unless something is in the way.
    let dir = w.path("new/dir");
    w.ok(&["new", "-d", "-n", "made", "-C", dir.to_str().unwrap()]);
    assert!(dir.is_dir());
    // Without a name, a session gets that of its directory.
    assert_eq!(w.ok(&["new", "-d", "-C", dir.to_str().unwrap(), "-r", "true"]), "local:dir\n");
    let blocked = w.path("config.toml").join("dir");
    assert!(!w.run(&["new", "-d", "-C", blocked.to_str().unwrap()]).status.success());
}

/// Run with `cargo test -- --ignored`. It needs a network that carries
/// multicast, and tells it about this machine for a few seconds.
#[test]
#[ignore = "announces on the local network"]
fn a_server_is_found_on_the_local_network() {
    let (server, client) = (World::new(), World::new());
    assert!(server.ok(&["broadcast"]).contains("does not announce"));
    // A daemon that is already running notices.
    server.ok(&["new", "local", "--name", "one", "--detached"]);
    let told = server.ok(&["broadcast", "on", "--port", "2222"]);
    let host = told.split('@').nth(1).unwrap().split(',').next().unwrap().to_owned();
    let found = client.ok(&["nearby"]);
    assert!(found.contains(&format!("@{host} --port 2222")), "{found}");
    server.ok(&["broadcast", "off"]);
    std::thread::sleep(Duration::from_secs(5));
    assert!(!client.ok(&["nearby"]).contains(&host));
    server.ok(&["shutdown"]);
}
