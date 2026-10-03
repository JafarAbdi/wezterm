---
tags:
  - multiplexing
---
# `session_db`

{{since('nightly')}}

Path to the SQLite file where `wezterm-mux-server` saves its local windows,
tabs, panes and scrollback. When the server starts, it rebuilds the newest
saved session before clients can attach, so a crash or reboot brings back the
same layout. The default is `sessions.db` in wezterm's data directory,
`~/.local/share/wezterm/sessions.db` on Linux.

Processes do not survive a crash. Each restored pane shows its old scrollback
and starts either:

* A fresh shell in its old working directory, or
* The program that reported a resume command via the
  [Program Resume Protocol (OSC 7577)](https://www.superlogical.com/rex/docs/build/program-resume).

Each local pane receives a per-pane `OSC7577_TOKEN` environment variable
(omitted for root, `ExecDomain`, flatpak, and WSL). Reports are authenticated
with that token and verified against the owning process's pid, uid, and pty,
so raw output or remote SSH hosts cannot register resume commands.

When resuming a program:

* If the configured default shell is `fish`, it is launched with
  `--init-command` running the program in the foreground after `config.fish`,
  so Ctrl+Z suspension works and exiting drops back to a fish prompt.
* For other shells, the resumed command is spawned directly as the pane's
  first process.
* If the report included an explicit `cwd` that no longer exists, the pane
  falls back to a fresh shell instead of resuming.

Only panes in local domains are saved. A tab holding a pane from any other
domain, such as an SSH or multiplexer domain, is skipped.

The server keeps the 20 newest snapshots. Only one server can own a given file.
