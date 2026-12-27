//! First contact with a server from a client without a terminal, against a real
//! sshd: ssh asks about the host key through a program.

use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tether::config::Server;
use tether::transport::{Target, check_with_askpass};

struct Cleanup(Child, tempfile::TempDir);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = Command::new(env!("CARGO_BIN_EXE_tether"))
            .arg("shutdown")
            .env("TETHER_STATE_DIR", self.1.path().join("s"))
            .env("TETHER_CONFIG", self.1.path().join("none"))
            .output();
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_host_key_is_asked_about_once() {
    // Short, because socket paths are limited to about 100 bytes.
    let dir = tempfile::Builder::new().prefix("tap").tempdir_in("/tmp").unwrap();
    let at = |n: &str| dir.path().join(n).display().to_string();
    for key in ["host", "user"] {
        let mut c = Command::new("ssh-keygen");
        assert!(c.args(["-q", "-N", "", "-t", "ed25519", "-f", &at(key)]).status().unwrap().success());
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = format!(
        "ListenAddress 127.0.0.1:{port}\nHostKey {}\nAuthorizedKeysFile {}\nPidFile none\n\
         StrictModes no\nUsePAM no\nPasswordAuthentication no\n",
        at("host"),
        at("user.pub")
    );
    std::fs::write(at("config"), config).unwrap();
    let mut sshd = Command::new("/usr/sbin/sshd");
    let sshd = sshd.args(["-D", "-e", "-f", &at("config")]).stderr(Stdio::null()).spawn().unwrap();
    let askpass = |answer: &str| {
        let file = dir.path().join(format!("ask-{answer}"));
        let script = format!("#!/bin/sh\necho \"$TETHER_ASKPASS $1\" >> {}\necho {answer}\n", at("asked"));
        std::fs::write(&file, script).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(&file).status().unwrap().success());
        file
    };
    let (yes, no) = (askpass("yes"), askpass("no"));
    let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let mut server = Server::typed("far", &format!("{}@127.0.0.1", user.trim()), Some(port));
    server.ssh_args =
        ["-F", "none", "-o", "IdentityAgent=none", "-i", &at("user"), "-o"].map(Into::into).into();
    server.ssh_args.push(format!("UserKnownHostsFile={}", at("known")));
    // Keeps the test's daemon apart from the user's own.
    let env = format!("env TETHER_STATE_DIR={} TETHER_CONFIG={}", at("s"), at("none"));
    server.remote_path = Some(format!("{env} {}", env!("CARGO_BIN_EXE_tether")));
    let target = Target::Ssh { program: "ssh".into(), server: server.clone() };
    let _cleanup = Cleanup(sshd, dir);
    for _ in 0..100 {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let e = target.connect().await.err().expect("an unknown host key").to_string();
    assert!(e.contains("verification failed"), "{e}");
    assert!(check_with_askpass(&target, &no).await.is_err());
    check_with_askpass(&target, &yes).await.unwrap();
    // From now on it goes without questions.
    target.connect().await.unwrap();

    let asked = std::fs::read_to_string(_cleanup.1.path().join("asked")).unwrap();
    assert_eq!(asked.matches("1 The authenticity of host").count(), 2, "{asked}");

    server.remote_path = Some("/nowhere/tether".into());
    let missing = Target::Ssh { program: "ssh".into(), server };
    let e = check_with_askpass(&missing, &yes).await.unwrap_err().to_string();
    assert!(e.contains("was not found"), "{e}");
}
