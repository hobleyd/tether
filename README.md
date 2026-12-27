# tether

Persistent terminal sessions on this machine and others, in one list. Sessions
keep running when you disconnect, and a dropped network heals by itself without
losing output or keystrokes. Built with Claude Code sessions in mind.

## Install

Install the same version on your computer and on every server:

```bash
cargo install --path .
```

or take a build from the GitHub releases (Ubuntu x86_64, macOS universal). Client
and server are the same binary.

Servers need nothing else: no open port, no service to set up. The daemon
starts by itself on first use.

## Use

Run `tether`. You see every server with its sessions.

| Key | |
|---|---|
| `enter` | attach to the session, or start one on the selected server |
| `n` | new session: name, directory, command (e.g. `claude`) |
| `r` | rename |
| `x` | kill |
| `a` / `D` | add / remove a server |
| `R` | refresh and retry connections |
| `q` | quit |

A yellow `◆` marks a session that rang the bell or sent a notification while
nobody was attached.

Inside a session everything goes to the program except `Ctrl-\`, which opens a menu:

| Key | |
|---|---|
| `Ctrl-\` `d` | detach, back to the list |
| `Ctrl-\` `r` | rename |
| `Ctrl-\` `\` | send a real `Ctrl-\` |

For scripts: `tether ls`, `new`, `attach`, `rename`, `kill`, `add`, `remove`.
Sessions are written `server:name`, or `name` for this machine.

```bash
tether add devbox me@devbox.example.com
tether new devbox --name api -C ~/src/api --run claude
tether attach devbox:api
```

## How it works

```
your terminal ─ tether ═ ssh ═ tether proxy ─ unix socket ─ tether daemon ─ shells
```

- **The daemon** owns the terminals, one per user per machine. It numbers every
  output byte and keeps the last 8 MB per session, plus the full screen state
  with 10,000 lines of scrollback.
- **Reconnecting** resumes at the exact byte where output stopped. If you were
  away for more than 8 MB of output, you get a rebuilt screen and scrollback instead.
- **Keystrokes** are numbered too. The client keeps them until the daemon
  confirms them and resends after a drop; the daemon ignores repeats. You can
  type while disconnected.
- **Dead links** are detected after 10 seconds of silence, or right after the
  computer wakes. Retries continue until you leave.
- Your terminal gets the program's output directly, so native scrollback,
  mouse, clipboard writes, images and keyboard protocols work.

## Security

- All network traffic goes through your system's `ssh`, with your keys,
  `known_hosts` and `~/.ssh/config`. tether adds no network listener and no
  cryptography of its own.
- The daemon listens on a Unix socket in a directory only you can open
  (`~/.local/state/tether`), and checks the user of each connection.
- Programs in a session can set your clipboard but not read it.
- As with plain ssh, a server you attach to controls what your terminal shows.

## Configuration

`~/.config/tether/config.toml`

```toml
# Attaching clears the terminal's own scrollback, so it holds only that
# session's history. Set to false to keep what was there.
clear_scrollback = true

[[server]]
name = "devbox"
ssh = "me@devbox.example.com"       # or a Host alias
port = 2222                         # optional
remote_path = "~/bin/tether"        # optional, if not on the usual paths
ssh_args = ["-i", "~/.ssh/devbox"]  # optional
```

## Limits

- Sessions live in the daemon's memory. They end if the server reboots, or the
  daemon stops (`tether shutdown`). Installing a new version does not affect a
  running daemon.
- Reconnecting needs an SSH key that works without prompts (ssh-agent is fine).
- A shared ssh `ControlMaster` is deliberately not used.
- When several clients attach to one session, it takes the size of the one last used.
- There are no split panes.
- Linux servers with `KillUserProcesses=yes` in logind end the daemon at logout;
  run `loginctl enable-linger` once.
- On a Mac server, a daemon first started over SSH may not be able to use the
  login keychain, which Claude Code uses for its login. If Claude asks you to log
  in, run `tether ls` once from a terminal on the Mac itself after a reboot.

## Development

`cargo test` includes end-to-end tests that cut and freeze connections while
data flows. `TETHER_STATE_DIR` and `TETHER_CONFIG` override the default locations.

To release, bump `version` in `Cargo.toml` and push to `main`. GitHub Actions tests
and builds every push, and publishes each version once.
