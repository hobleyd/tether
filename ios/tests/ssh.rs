//! The app's client against a real sshd and the real daemon, through a relay
//! that can cut the connection as a phone losing its network would.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tether_core::alacritty_terminal::grid::Dimensions;
use tether_core::proto::*;
use tether_core::screen::Size;
use tether_ios::client::{Client, Status};
use tether_ios::hosts::{self, Host};
use tether_ios::render::{frame, term_info};
use tether_ios::servers::Server;
use tether_ios::ssh;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

const SIZE: Size = Size { cols: 60, rows: 20 };

struct World {
    dir: tempfile::TempDir,
    sshd: Child,
    tether: PathBuf,
    server: Server,
    key: Arc<russh::keys::PrivateKey>,
    /// Cuts every relayed connection when changed.
    cut: watch::Sender<()>,
    /// While set, new connections get no answer.
    down: Arc<AtomicBool>,
}

impl Drop for World {
    fn drop(&mut self) {
        let state = self.dir.path().join("s");
        let _ = Command::new(&self.tether)
            .arg("shutdown")
            .env("TETHER_STATE_DIR", state)
            .env("TETHER_CONFIG", self.dir.path().join("none"))
            .output();
        let _ = self.sshd.kill();
        let _ = self.sshd.wait();
    }
}

/// `TETHER_BIN` names another version to test against.
fn build_tether() -> PathBuf {
    if let Some(bin) = std::env::var_os("TETHER_BIN") {
        return bin.into();
    }
    // This test is at <target>/<profile>/deps/ssh-….
    let exe = std::env::current_exe().unwrap();
    let target = exe.ancestors().nth(3).unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut c = Command::new(env!("CARGO"));
    c.args(["build", "--locked", "-p", "tether", "--target-dir"]).arg(target).current_dir(root);
    assert!(c.status().unwrap().success());
    target.join("debug/tether")
}

impl World {
    async fn new() -> World {
        let tether = tokio::task::spawn_blocking(build_tether).await.unwrap();
        // Short, because socket paths are limited to about 100 bytes.
        let dir = tempfile::Builder::new().prefix("tio").tempdir_in("/tmp").unwrap();
        let at = |n: &str| dir.path().join(n).display().to_string();
        let key = ssh::new_key().unwrap();
        std::fs::write(at("keys"), ssh::public_line(&key).unwrap()).unwrap();
        for kind in ["rsa", "ecdsa", "ed25519"] {
            let mut c = Command::new("ssh-keygen");
            assert!(c.args(["-q", "-N", "", "-t", kind, "-f", &at(kind)]).status().unwrap().success());
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let config = format!(
            "ListenAddress 127.0.0.1:{port}\nHostKey {}\nHostKey {}\nHostKey {}\nAuthorizedKeysFile {}\n\
             PidFile none\nStrictModes no\nUsePAM no\nPasswordAuthentication no\n",
            at("rsa"),
            at("ecdsa"),
            at("ed25519"),
            at("keys")
        );
        std::fs::write(at("config"), config).unwrap();
        let sshd = Command::new("/usr/sbin/sshd")
            .args(["-D", "-e", "-f", &at("config")])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();

        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = relay.local_addr().unwrap().port();
        let cut = watch::Sender::new(());
        let cuts = cut.subscribe();
        let down = Arc::new(AtomicBool::new(false));
        let is_down = down.clone();
        tokio::spawn(async move {
            while let Ok((mut a, _)) = relay.accept().await {
                let mut cuts = cuts.clone();
                cuts.mark_unchanged();
                let is_down = is_down.clone();
                tokio::spawn(async move {
                    while is_down.load(Ordering::SeqCst) {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let mut b = loop {
                        match TcpStream::connect(("127.0.0.1", port)).await {
                            Ok(b) => break b,
                            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                        }
                    };
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
                        _ = cuts.changed() => {}
                    }
                });
            }
        });

        let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
        let address = format!("{}@127.0.0.1:{relay_port}", user.trim());
        // Keeps the test's daemon apart from the user's own.
        let path =
            format!("env TETHER_STATE_DIR={} TETHER_CONFIG={} {}", at("s"), at("none"), tether.display());
        let server = Server::parse("far", &address, &path).unwrap();
        World { dir, sshd, tether, server, key: Arc::new(key), cut, down }
    }

    /// Accept the host key, as the user would.
    async fn trust(&mut self) {
        let e = ssh::connect(&self.server, &self.key).await.err().unwrap();
        let new = e.downcast_ref::<ssh::NewHostKey>().unwrap_or_else(|| panic!("{e:#}"));
        assert!(new.fingerprint.starts_with("SHA256:"));
        self.server.host_key = Some(new.key.clone());
    }

    async fn create(&self, name: &str) -> SessionInfo {
        let mut c = ssh::connect(&self.server, &self.key).await.unwrap();
        let session = NewSession {
            name: name.into(),
            cwd: "/".into(),
            command: "exec sh".into(),
            env: vec![],
            size: SIZE,
            term: term_info(),
        };
        c.link.tx.send(Request::Create(session)).unwrap();
        match c.link.rx.recv().await {
            Some(Reply::Created(s)) => s,
            r => panic!("{r:?}"),
        }
    }

    fn attach(&self, s: &SessionInfo) -> Client {
        let (server, key) = (self.server.clone(), self.key.clone());
        let dial: tether_ios::client::Dial = Arc::new(move || {
            let (server, key) = (server.clone(), key.clone());
            Box::pin(async move { ssh::connect(&server, &key).await })
        });
        let rt = tokio::runtime::Handle::current();
        Client::start(&rt, dial, s.id, s.name.clone(), SIZE, term_info(), Arc::new(|| {}))
    }
}

async fn until(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn shows(c: &Client, text: &str) -> bool {
    let v = c.view();
    let runs = frame(&v.screen, None).runs;
    (0..SIZE.rows as usize).any(|row| {
        let line: String = runs.iter().filter(|r| r.row == row).map(|r| r.text.as_str()).collect();
        line.contains(text)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_survives_lost_connections() {
    let mut w = World::new().await;
    w.trust().await;
    let s = w.create("work").await;
    let c = w.attach(&s);
    until("the session", || c.view().status == Status::Live).await;
    c.input(b"echo one-$((1+1))\r".to_vec());
    until("output", || shows(&c, "one-2")).await;

    // Output and typing continue across cuts, with nothing lost or repeated.
    c.input(b"for i in $(seq 1 400); do echo line-$i; sleep 0.005; done; echo all-$((40+2))\r".to_vec());
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        w.cut.send_replace(());
        c.input(b"#".to_vec());
    }
    until("the loop to end", || shows(&c, "all-42")).await;
    {
        let v = c.view();
        let first = -(v.screen.grid().history_size() as i32);
        let text = tether_ios::render::selected_text(&v.screen, (first, 0), (SIZE.rows as i32 - 1, 99));
        // The terminal echoes each "#" typed above in front of some line.
        assert_eq!(text.lines().filter(|l| l.starts_with("#line-")).count(), 3);
        let got: Vec<_> =
            text.lines().map(|l| l.trim_start_matches('#')).filter(|l| l.starts_with("line-")).collect();
        let want: Vec<_> = (1..=400).map(|i| format!("line-{i}")).collect();
        assert_eq!(got, want);
    }
    until("input to be confirmed", || c.view().unsent == 0).await;
    c.input(b"\x15echo two-$((2+1))\r".to_vec());
    until("typing after the cuts", || shows(&c, "two-3")).await;

    c.rename("renamed".into());
    until("the new name", || c.view().name == "renamed").await;
    c.input(b"exit 3\r".to_vec());
    until("the end", || c.view().status == Status::Ended { code: 3, before: false }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn typing_for_a_restarted_server_is_not_sent() {
    let mut w = World::new().await;
    w.trust().await;
    let s = w.create("again").await;
    let c = w.attach(&s);
    until("the session", || c.view().status == Status::Live).await;
    c.input(b"echo old-$((5+5))\r".to_vec());
    until("output", || shows(&c, "old-10")).await;

    let socket = tokio::net::UnixStream::connect(w.dir.path().join("s/daemon.sock")).await.unwrap();
    let daemon = socket.peer_cred().unwrap().pid().unwrap().to_string();
    drop(socket);
    w.down.store(true, Ordering::SeqCst);
    w.cut.send_replace(());
    until("the loss", || matches!(c.view().status, Status::Lost { .. })).await;
    let file = w.dir.path().join("typed");
    c.input(format!("touch {}\r", file.display()).into_bytes());
    assert!(Command::new("kill").arg(&daemon).status().unwrap().success());
    until("the daemon to stop", || {
        !Command::new("kill").args(["-0", &daemon]).stderr(Stdio::null()).status().unwrap().success()
    })
    .await;
    w.down.store(false, Ordering::SeqCst);

    until("the restored session", || c.view().status == Status::Live && c.view().notice.is_some()).await;
    assert_eq!(c.view().unsent, 0);
    until("its scrollback", || {
        let v = c.view();
        let first = -(v.screen.grid().history_size() as i32);
        tether_ios::render::selected_text(&v.screen, (first, 0), (SIZE.rows as i32 - 1, 99))
            .contains("old-10")
    })
    .await;
    c.input(b"echo new-$((6+6))\r".to_vec());
    until("the new shell", || shows(&c, "new-12")).await;
    assert!(!file.exists(), "input for the old shell reached the new one");
}

#[tokio::test(flavor = "multi_thread")]
async fn typing_just_before_leaving_arrives() {
    let mut w = World::new().await;
    w.trust().await;
    let s = w.create("leave").await;
    let c = w.attach(&s);
    until("the session", || c.view().status == Status::Live).await;
    c.input(b"echo left-$((3+4))\r".to_vec());
    drop(c);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let c = w.attach(&s);
    until("what was typed", || shows(&c, "left-7")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_list_asks_before_trusting_and_then_follows() {
    let mut w = World::new().await;
    let rt = tokio::runtime::Handle::current();
    let start = |server: &Server, key: &Arc<_>| {
        Host::start(&rt, server.clone(), Arc::clone(key), true, Arc::new(|| {}))
    };
    let h = start(&w.server, &w.key);
    until("a question", || matches!(h.view().status, hosts::Status::Untrusted { .. })).await;
    w.trust().await;

    let stranger = Arc::new(ssh::new_key().unwrap());
    let h = start(&w.server, &stranger);
    until("a refusal", || h.view().status == hosts::Status::Refused).await;

    let h = start(&w.server, &w.key);
    until("the list", || h.view().status == hosts::Status::Online).await;
    let s = w.create("listed").await;
    until("the session", || h.view().sessions.iter().any(|x| x.id == s.id)).await;
    assert!(matches!(h.call(Request::Kill { id: s.id }).await, Ok(Reply::Ok)));
    until("its end", || h.view().sessions.is_empty()).await;

    // Another key in place of the accepted one is refused outright.
    let mut other = w.server.clone();
    other.host_key = Some(ssh::public_line(&stranger).unwrap().replace(" tether-iphone", ""));
    let e = ssh::connect(&other, &w.key).await.err().unwrap();
    assert!(e.to_string().contains("has changed"), "{e:#}");

    // Every kind of host key can be pinned, not just the server's favourite.
    for kind in ["rsa", "ecdsa", "ed25519"] {
        let line = std::fs::read_to_string(w.dir.path().join(format!("{kind}.pub"))).unwrap();
        let mut pinned = w.server.clone();
        pinned.host_key = Some(line.split(' ').take(2).collect::<Vec<_>>().join(" "));
        ssh::connect(&pinned, &w.key).await.unwrap_or_else(|e| panic!("{kind}: {e:#}"));
    }

    let mut missing = w.server.clone();
    missing.remote_path = Some("/nowhere/tether".into());
    let e = ssh::connect(&missing, &w.key).await.err().unwrap();
    assert!(e.to_string().contains("not installed"), "{e:#}");
}
