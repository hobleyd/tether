mod attach;
mod daemon;
mod picker;
mod process;
mod session;
mod store;
mod term;

use anyhow::{Context, Result, bail};
use attach::Outcome;
use clap::{Parser, Subcommand};
use config::{Config, LOCAL, Server};
use manager::Manager;
use nearby::Browser;
use picker::{Action, Picker};
use proto::*;
use screen::{TermInfo, clean};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tether::{config, manager, nearby, paths, transport};
use tether_core::{proto, screen};
use transport::Target;

/// Persistent terminal sessions on this and other machines, over SSH.
///
/// Run without arguments for the session list. Inside a session, press Ctrl-\
/// for the menu (d detaches, r renames).
///
/// Sessions are written as `server:name`, or just `name` for this machine.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List sessions on all servers, or on one
    Ls { server: Option<String> },
    /// Attach to a session
    Attach { session: String },
    /// Create a session and attach to it
    New {
        /// Where to create it
        #[arg(default_value = LOCAL)]
        server: String,
        #[arg(short, long, default_value = "")]
        name: String,
        /// Working directory on the server, created if missing
        #[arg(short = 'C', long, default_value = "")]
        dir: String,
        /// Command to type into the new shell, e.g. claude
        #[arg(short, long, default_value = "")]
        run: String,
        /// Create it without attaching
        #[arg(short, long)]
        detached: bool,
    },
    /// Rename a session
    Rename { session: String, name: String },
    /// Kill a session and everything running in it
    Kill { session: String },
    /// Add a server
    Add {
        name: String,
        /// user@host, or a Host alias from ~/.ssh/config
        ssh: String,
        #[arg(short, long)]
        port: Option<u16>,
        /// Path of tether on the server
        #[arg(long)]
        remote_path: Option<String>,
    },
    /// Remove a server from the list; its sessions keep running
    Remove { name: String },
    /// List servers that announce themselves on the local network
    Nearby,
    /// Announce this machine on the local network, so clients need no DNS
    /// entry or fixed address for it
    ///
    /// Anyone on the network can then see its name, your user name and its SSH
    /// port. Logging in still takes SSH, as before.
    Broadcast {
        /// Without this, say whether it is on
        #[arg(value_enum)]
        switch: Option<Switch>,
        /// Where this machine's SSH server listens, if not on 22
        #[arg(short, long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
    },
    /// Stop this machine's daemon, and the programs in its sessions
    ///
    /// The sessions are saved, and restored when the daemon next starts, as
    /// after a reboot. To end one for good, use `kill`.
    Shutdown,
    /// Run the daemon in the foreground (normally started automatically)
    Daemon,
    /// Connect stdin/stdout to the daemon (run over SSH by clients)
    #[command(hide = true)]
    Proxy,
}

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
enum Switch {
    On,
    Off,
}

#[tokio::main]
async fn main() {
    let code = match run(Cli::parse()).await {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tether: {e:#}");
            1
        }
    };
    // Do not wait for background tasks such as half-open connections.
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<()> {
    let Some(cmd) = cli.command else { return browse().await };
    match cmd {
        Cmd::Daemon => return daemon::run().await,
        Cmd::Proxy => return tokio::task::block_in_place(transport::proxy),
        _ => {}
    }
    let mut config = Config::load()?;
    match cmd {
        Cmd::Ls { server } => {
            let names = match server {
                Some(s) => vec![s],
                None => std::iter::once(LOCAL.into())
                    .chain(config.servers.iter().map(|s| s.name.clone()))
                    .collect(),
            };
            let mut tasks = vec![];
            for n in names {
                let target = Target::find(&config, &n)?;
                tasks.push((n, tokio::spawn(async move { sessions(&mut target.connect().await?).await })));
            }
            let mut failed = false;
            for (server, task) in tasks {
                match task.await? {
                    Ok(list) => {
                        for s in list {
                            let state = match s.exited {
                                Some(c) => format!("ended ({c})"),
                                None if s.attached > 0 => "attached".into(),
                                None => picker::ago(s.idle_secs),
                            };
                            let what = if s.title.is_empty() { &s.command } else { &s.title };
                            println!("{server}:{}\t{state}\t{}", clean(&s.name, 64), clean(what, 200));
                        }
                    }
                    Err(e) => {
                        failed = true;
                        eprintln!("{server}: {e:#}");
                    }
                }
            }
            if failed {
                bail!("some servers could not be reached");
            }
        }
        Cmd::Attach { session } => {
            let (target, _, s) = find(&config, &session).await?;
            attach_once(&config, &target, s, None).await?;
        }
        Cmd::New { server, name, dir, run, detached } => {
            let target = Target::find(&config, &server)?;
            let raw = if detached { None } else { Some(term::Raw::enter()?) };
            let info = if detached { TermInfo::default() } else { term::probe() };
            let mut conn = target.connect().await?;
            match conn.call(Request::Create(picker::new_session(name, dir, run, &info))).await? {
                Reply::Created(s) if detached => println!("{server}:{}", s.name),
                Reply::Created(s) => attach_once(&config, &target, s, raw.map(|r| (r, info))).await?,
                Reply::Error(e) => bail!(e),
                _ => bail!("unexpected reply"),
            }
        }
        Cmd::Rename { session, name } => {
            let (_, mut conn, s) = find(&config, &session).await?;
            expect_ok(conn.call(Request::Rename { id: s.id, name }).await?)?;
        }
        Cmd::Kill { session } => {
            let (_, mut conn, s) = find(&config, &session).await?;
            expect_ok(conn.call(Request::Kill { id: s.id }).await?)?;
        }
        Cmd::Add { name, ssh, port, remote_path } => {
            let server = Server { name: name.clone(), ssh, port, remote_path, ssh_args: vec![] };
            config.add(server)?;
            if verify(&Target::find(&config, &name)?).await {
                println!("added {name}");
            } else {
                println!("added {name}, but it is not usable yet (see above)");
            }
        }
        Cmd::Remove { name } => config.remove(&name)?,
        Cmd::Nearby => {
            let browser = Browser::start(Arc::new(|| {}))?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let found = browser.new_ones([]);
            if found.is_empty() {
                eprintln!("No other server on this network announces itself.");
                eprintln!("Run `tether broadcast on` on a server to have it do so.");
            }
            for n in found {
                let have = config.servers.iter().find(|s| s.host() == n.host);
                let port = if n.port == 22 { String::new() } else { format!(" --port {}", n.port) };
                match have {
                    Some(s) => println!("{}\tadded as {}", n.name, s.name),
                    None => println!("{}\ttether add {} {}{port}", n.name, quoted(&n.name), n.address()),
                }
            }
        }
        Cmd::Broadcast { switch, port } => {
            if switch.is_some() || port.is_some() {
                let on = switch.map_or(config.broadcast, |s| s == Switch::On);
                config.set_broadcast(on, port)?;
            }
            if !config.broadcast {
                println!("This machine does not announce itself.");
                return Ok(());
            }
            confirm_broadcast().await?;
        }
        Cmd::Shutdown => shutdown().await?,
        Cmd::Daemon | Cmd::Proxy => unreachable!(),
    }
    Ok(())
}

/// For pasting into a shell. Names come from the network.
fn quoted(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) && !s.starts_with('-') {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Start the daemon if needed, and listen for its announcement.
async fn confirm_broadcast() -> Result<()> {
    let browser = Browser::start(Arc::new(|| {}))?;
    Target::Local.connect().await?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if let Some(n) = browser.hears_own() {
            println!("This machine announces itself as {} ({}, port {}).", n.name, n.address(), n.port);
            println!("It does so while its daemon runs; have that start at boot (see the README).");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    bail!(
        "broadcasting is on, but nothing was heard. A daemon older than this version must be restarted \
         first, which ends the programs in its sessions. Otherwise see {}, and allow UDP port 5353 in the \
         firewall.",
        paths::state_dir()?.join("daemon.log").display()
    )
}

async fn shutdown() -> Result<()> {
    // Connecting as usual would start a daemon, and every session with it.
    if std::os::unix::net::UnixStream::connect(paths::socket()?).is_err() {
        println!("The daemon is not running.");
        return Ok(());
    }
    let mut conn = Target::Local.connect().await?;
    if conn.version < 3 {
        bail!(
            "the running daemon is an older version, which would delete its sessions. \
             Stop it with SIGTERM instead, which saves them: pkill -u $USER -f 'tether daemon'"
        );
    }
    expect_ok(conn.call(Request::Shutdown).await?)?;
    // It closes the connection by ending, once everything is saved.
    let ended = async { while conn.link.rx.recv().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(15), ended).await.is_err() {
        bail!("the daemon is still stopping");
    }
    Ok(())
}

fn expect_ok(r: Reply) -> Result<()> {
    match r {
        Reply::Ok => Ok(()),
        Reply::Error(e) => bail!(e),
        _ => bail!("unexpected reply"),
    }
}

async fn sessions(conn: &mut Conn) -> Result<Vec<SessionInfo>> {
    match conn.call(Request::List).await? {
        Reply::Sessions(s) => Ok(s),
        _ => bail!("unexpected reply"),
    }
}

/// Look up `server:name`, or `name` on this machine.
async fn find(config: &Config, session: &str) -> Result<(Target, Conn, SessionInfo)> {
    let known = |s: &str| s == LOCAL || config.servers.iter().any(|o| o.name == s);
    let (server, name) = match session.split_once(':') {
        Some((s, n)) if known(s) => (s, n),
        _ => (LOCAL, session),
    };
    let target = Target::find(config, server)?;
    let mut conn = target.connect().await?;
    let found = sessions(&mut conn).await?.into_iter().find(|s| s.name == name);
    let s = found.with_context(|| format!("no session named \"{name}\" on {server}"))?;
    Ok((target, conn, s))
}

async fn attach_once(
    config: &Config,
    target: &Target,
    mut s: SessionInfo,
    ready: Option<(term::Raw, TermInfo)>,
) -> Result<()> {
    term::install_panic_hook();
    let (raw, info) = match ready {
        Some(r) => r,
        None => {
            let raw = term::Raw::enter()?;
            (raw, term::probe())
        }
    };
    let outcome = attach::run(target, s.id, &mut s.name, &info, config.clear_scrollback).await;
    drop(raw);
    match outcome? {
        Outcome::Detached => println!("[detached]"),
        Outcome::Ended => println!("[session ended]"),
        Outcome::Quit => {}
    }
    Ok(())
}

/// Try a server unattended, and if that fails let the user talk to ssh.
async fn verify(target: &Target) -> bool {
    println!("Connecting to {}…", target.name());
    let Err(e) = target.connect().await else { return true };
    println!("{e:#}\n\nTrying again interactively:\n");
    if !tokio::task::block_in_place(|| transport::check_interactively(target)) {
        return false;
    }
    match target.connect().await {
        Ok(_) => true,
        Err(e) => {
            println!("\nThat worked, but connecting without prompts did not: {e:#}");
            println!("tether reconnects by itself, so it needs an SSH key it can use unattended.");
            println!("Set one up with ssh-copy-id, and load it with ssh-add if it has a passphrase.");
            false
        }
    }
}

/// The main screen: pick a session, attach, come back.
async fn browse() -> Result<()> {
    let mut config = Config::load()?;
    let raw = term::Raw::enter()?;
    term::install_panic_hook();
    let info = term::probe();
    // Without a network there is nothing to find.
    let mut picker = Picker::new(Browser::start(Arc::new(|| {})).ok());
    let start = |c: &Config, name: &str| {
        Ok::<_, anyhow::Error>(Manager::start(Target::find(c, name)?, Arc::new(|| {})))
    };
    let mut managers = vec![start(&config, LOCAL)?];
    for s in &config.servers {
        managers.push(start(&config, &s.name)?);
    }
    loop {
        match tokio::task::block_in_place(|| picker.run(&managers, &info))? {
            Action::Quit => return Ok(()),
            Action::Attach { server, id, mut name } => {
                managers.iter().for_each(|m| m.pause(true));
                let target = managers[server].target.clone();
                picker.select_session(target.name(), id);
                let r = attach::run(&target, id, &mut name, &info, config.clear_scrollback).await;
                managers[server].renamed(id, &name);
                managers.iter().for_each(|m| m.pause(false));
                match r {
                    Ok(Outcome::Quit) => return Ok(()),
                    Ok(Outcome::Detached) => {}
                    Ok(Outcome::Ended) => {
                        picker.select_server(target.name());
                        picker.say(format!("\"{name}\" ended"));
                    }
                    Err(e) => {
                        picker.select_server(target.name());
                        picker.say(format!("{name}: {e:#}"));
                    }
                }
            }
            Action::AddServer(s) => {
                let name = s.name.clone();
                if let Err(e) = config.add(s) {
                    picker.say(format!("{e:#}"));
                    continue;
                }
                let target = Target::find(&config, &name)?;
                verify_in_terminal(&raw, &target).await?;
                managers.push(Manager::start(target, Arc::new(|| {})));
                picker.select_server(&name);
            }
            Action::RemoveServer(name) => match config.remove(&name) {
                Ok(()) => managers.retain(|m| m.target.name() != name),
                Err(e) => picker.say(format!("{e:#}")),
            },
        }
    }
}

/// Check a new server on the normal screen, where ssh can ask questions.
async fn verify_in_terminal(raw: &term::Raw, target: &Target) -> Result<()> {
    raw.suspended(|| {
        tokio::task::block_in_place(|| {
            let ok = tokio::runtime::Handle::current().block_on(verify(target));
            if !ok {
                println!("\nThe server was added and will be retried. Press Enter to continue.");
                let _ = std::io::stdin().read_line(&mut String::new());
            }
        })
    })
}
