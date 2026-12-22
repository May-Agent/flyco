//! `flycod` — flyco's execution-plane daemon.
//!
//! One instance runs on every session VM. It supervises the coding harness,
//! normalizes its stream to [`flyco_core::HarnessEvent`], routes tool
//! approvals to flyco's own UI rather than to the model, and owns the
//! session transcript so a session can resume onto a different machine.
//!
//! The control plane ([`flyco_api`]) is a Cloudflare Worker on wasm32: no
//! processes, no sockets it can hold open, no tokio. Everything
//! process-shaped therefore lives here, and the two halves agree only on
//! [`flyco_core`].
//!
//! # What is here
//!
//! - [`config`] — the daemon's TOML configuration.
//! - [`harness`] — the harness abstraction and unified ACP driver
//!   (in-process `claude-acp`, in-process `codex-acp`, and subprocess ACP).
//! - [`control`] — the control-plane connection: the relay's command
//!   stream and frame posts, the REST client beside them, and the
//!   transcript store that makes a session resumable onto any machine.
//! - [`repl`] — a line-oriented stand-in for the control plane, used to
//!   drive and verify a session from a terminal.
//! - [`terminal`] — a PTY-backed `fish` shell relayed to the browser.
//! - [`shell`] — the one-off `bash -c` behind a composer message beginning
//!   with `!`: bounded in time and in output, cancelled by Stop, and never
//!   shown to the harness.
//! - [`workdir`] — the read-only view of the checkout behind the `Files`
//!   and `Diff` tabs: one directory, one text file, or the whole diff
//!   against the branch the session started from.
//! - [`git`] — `git status --short` polling, dirty-tree keep-awake, and
//!   workdir snapshots for automatic archive.
//! - [`host`] — the daemon's other role: on a machine the user owns,
//!   `flycod host` enrols the machine and runs the session containers the
//!   control plane sends it, each of which has a `flycod run` inside it.
//! - [`mcp`] — the local stdio MCP server, which is the *only* sanctioned
//!   way an agent acts on its own session: what machine it is on, what the
//!   budget has left, and moving to another machine.
//! - [`mount`] — telling the harness to run that server and only the
//!   servers flyco named, through root-owned configuration the agent's user
//!   cannot write, and refusing a session whose harness came up without it.
//! - [`skills`] — downloading the session owner's skill bundles at start
//!   and installing them into the harness's global skills directory, before
//!   the harness exists to read it.
//! - [`spot`] — the provider's eviction notice, watched on the machine's own
//!   instance-metadata endpoint, and the disk flush the daemon answers it
//!   with. The agent takes no part in a reclamation and is told about it
//!   afterwards.
//! - [`stop`] — the same event on a machine with no disk: the platform's
//!   `SIGTERM` on a managed container, which takes the working tree with it
//!   and so has the daemon write the workdir patch out before it goes.
//! - [`notice`] — every sentence flyco says to the agent, compiled from a
//!   template rather than assembled from strings.
//!
//! `flycod run` picks between [`control`] and [`repl`] on whether the
//! configuration names a control plane, and logs which it chose.
//! `flycod mcp` is a second process, launched by the harness rather than by
//! the machine, speaking MCP over its own stdio.
//!
//! [`flyco_api`]: https://github.com/May-Agent/flyco/tree/main/crates/api

pub mod codespace;
pub mod config;
pub mod control;
pub mod desktop;
pub mod gateway;
pub mod git;
pub mod handoff;
pub mod harness;
pub mod hook;
pub mod host;
pub mod lock;
pub mod mcp;
pub mod mcp_broker;
pub mod mount;
pub mod notice;
pub mod privilege;
pub mod repl;
pub mod shell;
pub mod skills;
pub mod spot;
pub mod stop;
pub mod swarm;
pub mod terminal;
pub mod tui;
pub mod workdir;

#[cfg(test)]
mod testing;
