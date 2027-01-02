# tether

Persistent terminal sessions on this machine and others, in one list. Sessions
keep running when you disconnect, and a dropped network heals by itself without
losing output or keystrokes. After a shutdown or a crash they are restored, Claude
Code conversations included.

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
nobody was attached. A name in bold italics shows something you have not seen yet.
Changes below the line you type on, such as in a status line, do not count.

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

A new session's directory is created if it does not exist. Without a name, the session
gets that of its directory, or of its command if it starts in your home directory.

## Servers without a fixed address

A server can announce itself on the local network, so that it needs neither a DNS
entry nor a fixed IP address. On the server:

```bash
tether broadcast on              # --port 2222 if its SSH server is not on 22
```

Clients on the same network then offer it: `tether` when you press `a` (then `ctrl-n`),
the Mac app at the bottom of the sidebar, and the iPhone app at the end of the list.
`tether nearby` prints the command that adds it.

It is saved as `user@tether-<id>.local`, a name that stays the same for good. Clients
look up its current address each time they connect, so it may change at any time.

- Connecting is still `ssh`, with the same keys and host key checks. Only the finding
  is new.
- It works within one network. Across routers, VPNs and guest Wi-Fi that keeps
  devices apart, use an address as before.
- The server must allow UDP port 5353 (mDNS) in its firewall, besides SSH.
- Only a running daemon announces, so have it start at boot: see
  [After a reboot](#after-a-reboot).
- A daemon from before version 0.4 must be restarted once, which ends the programs in
  its sessions. After that, `tether broadcast on` and `off` work within seconds.

## Mac app

`mac/` is a Mac app for the same sessions, with the list at the left and a terminal
at the right. It uses the same configuration, `ssh`, keys and daemon as `tether` in a
terminal, so the two can be used side by side. It needs macOS 14. To build it on a
Mac with Rust and Xcode's command line tools:

```bash
mac/build-app.sh --install       # into /Applications
```

The app in the GitHub releases (`tether-app-…`) is not notarized, so macOS blocks it
at first; allow it under *Privacy & Security* in System Settings.

| Key | |
|---|---|
| `⌘N` / `⇧⌘N` | new session / add a server |
| `⇧⌘]` / `⇧⌘[` | next / previous session |
| `⌘R` | reconnect now |
| `⌘+` `⌘-` `⌘0` | text size |

- Right-click a session or server to rename, end or remove it. Choosing another
  session or quitting leaves the last one running.
- If a server needs a host key accepted or a password, `ssh` asks in a window when
  you add the server or click its error. Reconnecting still needs a key that works
  without prompts.
- Drag to select text. In programs that use the mouse, hold `⇧` or `⌥` while dragging.
  `⌘`-click opens a link.
- `⌥` types accents; *Edit › Use Option as Meta Key* changes that.
- The Dock icon counts the sessions that want attention.
- The app contains `tether` and starts this Mac's daemon with it if none is running.
  For the `tether` command itself, install it as above.

## iPhone

`ios/` is an iPhone app for the same sessions. It needs nothing extra on the
server. To install it from a Mac with Xcode, Rust and a paired iPhone:

```bash
rustup target add aarch64-apple-ios
brew install xcodegen
ios/tools/ios-device.sh          # or: ios/tools/ios-device.sh "<name or UDID>"
```

Tap `+` and enter `user@host`. The app shows the server's host key to accept, then
offers to add the phone's own SSH key with a password (used once, not saved) or to
copy it. To set the key up by hand first, copy it from the same prompt as the address
and add it as a line of `~/.ssh/authorized_keys` on the server.

Swipe a session left to rename or end it.

The keyboard types exactly what you tap: no capitals, corrections, curly quotes or
double-space full stops. Above it is a row of the keys iOS lacks:

- Swipe the row for more. Claude Code sessions get `esc`, arrows, `/`, `⏎`, `⇧tab`
  and `^C` first; shells get `ctrl`, `tab` and arrows first.
- `ctrl` and `alt` apply to the next key. Double-tap to lock them. Arrows repeat
  when held.
- The pencil opens a box for writing prose, with autocorrect and dictation. *Send*
  presses Return, *Insert* does not.
- The row stays when the keyboard is hidden. Shells open with the keyboard up,
  Claude Code sessions with it down.

In the terminal, tap to type, drag to scroll, pinch to change the text size, and
hold then drag to copy. Double-tap a word in Claude Code's prompt and type or
paste to replace it.

iOS suspends apps in the background, so the connection drops there and resumes
at the same byte when you return. The app cannot notify you while it is suspended.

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

## After a reboot

Programs cannot outlive a reboot, but sessions are saved and come back when the
daemon next starts, with their name, scrollback and directory. In each one:

- **Claude Code** is started again in the same conversation (`claude --resume`),
  with its model and permission options. A turn that was interrupted is not continued.
- **Any other program** that was running has its command typed at the prompt but
  not run, since running it twice might do harm. Press Enter to start it.
- **What you typed** while the server was away is not sent, as it was meant for
  the old programs.

An orderly shutdown saves everything, whether of the machine or of the daemon alone
with `tether shutdown`. After a crash or power cut, up to the last
minute of scrollback is missing. Full-screen programs' contents, shell variables
and background jobs are not restored.

The daemon starts when a client first connects. To start it at boot on Linux,
run `tether daemon` as a systemd user service with `KillMode=mixed` (so that it
can save before its programs are stopped) and `loginctl enable-linger`.

Only `tether kill`, or ending a session in one of the apps, forgets it for good.

## Security

- All network traffic goes through your system's `ssh`, with your keys,
  `known_hosts` and `~/.ssh/config`. tether adds no network listener and no
  cryptography of its own. (The iPhone app differs, see below.)
- `tether broadcast on` tells everyone on the local network the machine's name, your
  user name and the SSH port, and has the daemon answer mDNS queries (UDP 5353). It is
  off unless you turn it on. Announcements are not trusted: another machine could claim
  a server's name, but not its SSH host key.
- iOS has no `ssh` to use, so the iPhone app has its own client ([russh]). Its key is
  made on the phone and kept in the keychain of that device only. Each server's host
  key must be accepted once, and a changed one is refused.
- The daemon listens on a Unix socket in a directory only you can open
  (`~/.local/state/tether`), and checks the user of each connection.
- Sessions, including their scrollback, are saved unencrypted in that directory,
  readable only by you. Set `save_sessions = false` on the server to keep them in
  memory only; this deletes what was saved when the daemon next starts.
- Programs in a session can set your clipboard but not read it.
- As with plain ssh, a server you attach to controls what your terminal shows.

## Configuration

`~/.config/tether/config.toml`

```toml
# Attaching clears the terminal's own scrollback, so it holds only that
# session's history. Set to false to keep what was there.
clear_scrollback = true

# Read by the daemon on this machine: restore sessions after a reboot.
save_sessions = true

# Read by the daemon on this machine, also while it runs: announce it on the
# local network, and the port its SSH server is on. See "tether broadcast".
broadcast = false
broadcast_port = 22

[[server]]
name = "devbox"
ssh = "me@devbox.example.com"       # or a Host alias
port = 2222                         # optional
remote_path = "~/bin/tether"        # optional, if not on the usual paths
ssh_args = ["-i", "~/.ssh/devbox"]  # optional
```

## Limits

- Installing a new version does not affect a running daemon. `tether shutdown` stops
  it, and the next one restores the sessions as after a reboot. Daemons up to 0.4.2
  delete them on `tether shutdown`: stop those with SIGTERM
  (`pkill -u $USER -f 'tether daemon'`), which does save them.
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

`cargo test --workspace` includes end-to-end tests that cut and freeze connections
while data flows. Some need `/usr/sbin/sshd`. `TETHER_STATE_DIR` and `TETHER_CONFIG` override the default locations.

`core/` holds what all clients share, and `src/lib.rs` what the terminal client shares
with the Mac app. Only `ios/src/ui` and `mac/src/ui` need a Mac to run; the rest is
tested on any system. To check the Mac app's code elsewhere:
`cargo clippy -p tether-mac --target aarch64-apple-darwin`.

To release, bump `version` in `Cargo.toml` and push to `main`. GitHub Actions tests
and builds every push, and publishes each version once.

## License

[GPL-3.0](LICENSE)

[russh]: https://github.com/warp-tech/russh
