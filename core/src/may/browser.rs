//! The May browser relay's wire types.
//!
//! A May session can run a private, in-memory browser on its machine. The
//! control plane relays the browser between the daemon that owns the
//! process and the browser viewer holding the screen: commands go room
//! to daemon as [`BrowserCommand`], reports come back as
//! [`BrowserReport`]. Neither is a client command and neither is a
//! transcript event — the whole exchange is volatile: a closed watcher
//! ends the lease, an attach ends everything, and nothing is stored past
//! the activation's memory.
//!
//! Ordering is the `revision`, not a sequence: every lifecycle move —
//! start, stop, take, release, transfer, loss, failure — mints a fresh
//! random revision, and a command or report naming any other revision is
//! stale by construction. No id is ever reused, so a fast old stream and
//! a slow new one cannot be told apart by accident.
use serde::{Deserialize, Serialize};

use crate::id::WorkdirRequestId;
use crate::wire::DesktopInputEvent;

/// The largest decoded JPEG a `picture` report may carry — 512 KiB raw,
/// well past a 1080p capture at any sane quality.
pub const BROWSER_JPEG_BYTES_MAX: usize = 512 * 1024;

/// The most input events one activation may hold queued for the daemon
/// across every pending input action.
pub const BROWSER_INPUT_EVENTS_MAX: usize = 4096;

/// One request against the session's browser.
///
/// `Start`/`Stop`/`Take`/`Release` are lifecycle moves and bump the
/// revision; `Input`/`Navigate`/`Viewport`/`Tunnel` act inside the
/// browser the current revision owns and carry it unchanged. Tagged on
/// `kind` rather than `type`, the convention nested actions follow.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserAction {
    /// Start the browser — accepted while `Off` or `Failed`.
    Start,
    /// Stop it — accepted while `Watching` (or `Failed`, to recover).
    Stop,
    /// Take the screen — accepted while `Watching`, or `Driving` under
    /// another watcher, which transfers the drive.
    Take,
    /// Hand the screen back — accepted only from the watcher that owns
    /// the drive or a take still being confirmed.
    Release,
    /// One batch of the driving watcher's input — keystrokes and clicks,
    /// in the order the user produced them.
    Input {
        /// The events.
        events: Vec<DesktopInputEvent>,
    },
    /// Point the browser at a URL — `http`/`https`, no userinfo.
    Navigate {
        /// The address to open.
        url: String,
    },
    /// Resize the browser's viewport.
    Viewport {
        /// Width in CSS pixels.
        width: u16,
        /// Height in CSS pixels.
        height: u16,
    },
    /// Open a local port through the browser machine.
    Tunnel {
        /// The port.
        port: u16,
    },
}

impl std::fmt::Debug for BrowserAction {
    /// Input is private — it is the user's own keystrokes — so Debug
    /// names the action and never quotes it.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start => formatter.write_str("BrowserAction::Start"),
            Self::Stop => formatter.write_str("BrowserAction::Stop"),
            Self::Take => formatter.write_str("BrowserAction::Take"),
            Self::Release => formatter.write_str("BrowserAction::Release"),
            Self::Input { .. } => formatter.write_str("BrowserAction::Input(private)"),
            Self::Navigate { .. } => formatter.write_str("BrowserAction::Navigate"),
            Self::Viewport { .. } => formatter.write_str("BrowserAction::Viewport"),
            Self::Tunnel { .. } => formatter.write_str("BrowserAction::Tunnel"),
        }
    }
}

/// What a watcher posts to the room: which watcher it is, the revision
/// its action was decided against, and the action itself.
///
/// The `revision` is the optimistic-concurrency token: an action decided
/// against a state the room has since moved on from is refused, so two
/// viewers can never race lifecycle moves onto each other's screen.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BrowserRequest {
    /// The caller's watcher id — minted by the room's stream hello.
    pub watcher: WorkdirRequestId,
    /// The revision the action was decided against.
    pub revision: WorkdirRequestId,
    /// The action.
    pub action: BrowserAction,
}

impl std::fmt::Debug for BrowserRequest {
    /// The action may carry input — private — so Debug is one word.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BrowserRequest(private)")
    }
}

/// Where the session's browser is in its lifecycle.
///
/// The room announces the pending halves (`Starting`, `Taking`,
/// `Releasing`, `Stopping`) the moment it accepts the move; the daemon
/// confirms the settled halves (`Off`, `Watching`, `Driving`, `Failed`)
/// through [`BrowserReport::State`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BrowserPhase {
    /// No browser is running.
    Off,
    /// A start is queued; the daemon is bringing the browser up.
    Starting,
    /// The browser is up and streaming; nobody drives it.
    Watching,
    /// A take is queued; the daemon is handing the drive over.
    Taking,
    /// A watcher owns the screen — its input alone is relayed.
    Driving,
    /// A release is queued; the daemon is handing the drive back.
    Releasing,
    /// A stop is queued; the daemon is shutting the browser down.
    Stopping,
    /// The browser could not be provided or died unrecoverably.
    Failed,
}

/// What the room hands the daemon about the session's browser.
///
/// `Sync` is the room's own word on membership — who watches, who drives
/// — emitted on every edge: a first viewer, the last one leaving, an
/// owner released. `Action` is one accepted request, revision-tagged so
/// a command that outlives the move it was issued under is dropped by
/// the daemon instead of applied to a browser that no longer exists.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserCommand {
    /// The watching/driving aggregate changed — membership only.
    Sync {
        /// The revision this membership edge minted.
        revision: WorkdirRequestId,
        /// Whether at least one watcher holds a stream.
        watching: bool,
        /// Whether a watcher owns the drive.
        driving: bool,
    },
    /// One accepted browser action.
    Action {
        /// The revision the action was accepted under.
        revision: WorkdirRequestId,
        /// The action.
        action: BrowserAction,
    },
}

impl std::fmt::Debug for BrowserCommand {
    /// An action may carry input — private — so Debug names the kind and
    /// the revision, never the payload.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sync { .. } => formatter.write_str("BrowserCommand::Sync"),
            Self::Action { .. } => formatter.write_str("BrowserCommand::Action"),
        }
    }
}

/// What the daemon reports back about the session's browser.
///
/// `State` answers a pending move — or reports a hard failure — under
/// the revision it was issued for; a report naming another revision is
/// stale and dropped. `Picture` carries the latest screenshot, a base64
/// JPEG of at most [`BROWSER_JPEG_BYTES_MAX`] decoded bytes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowserReport {
    /// The browser's phase under `revision`.
    State {
        /// The revision this answers.
        revision: WorkdirRequestId,
        /// The phase the browser is in.
        phase: BrowserPhase,
    },
    /// The newest screenshot under `revision`.
    Picture {
        /// The revision this answers.
        revision: WorkdirRequestId,
        /// The JPEG, base64 — decoded length bounded by
        /// [`BROWSER_JPEG_BYTES_MAX`].
        jpeg: String,
    },
}

impl std::fmt::Debug for BrowserReport {
    /// A picture is the user's screen — Debug names the report, never
    /// the image.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::State { revision, phase } => formatter
                .debug_struct("BrowserReport::State")
                .field("revision", revision)
                .field("phase", phase)
                .finish(),
            Self::Picture { revision, .. } => formatter
                .debug_struct("BrowserReport::Picture")
                .field("revision", revision)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_wire_types_round_trip() {
        let revision = WorkdirRequestId::generate();
        for action in [
            BrowserAction::Start,
            BrowserAction::Stop,
            BrowserAction::Take,
            BrowserAction::Release,
            BrowserAction::Input {
                events: vec![DesktopInputEvent::Move { x: 1, y: 2 }],
            },
            BrowserAction::Navigate {
                url: "https://example.com/".to_owned(),
            },
            BrowserAction::Viewport {
                width: 1280,
                height: 800,
            },
            BrowserAction::Tunnel { port: 8080 },
        ] {
            let json = serde_json::to_string(&action).expect("an action encodes");
            assert_eq!(
                serde_json::from_str::<BrowserAction>(&json).expect("it parses back"),
                action
            );
        }
        let request = BrowserRequest {
            watcher: WorkdirRequestId::generate(),
            revision,
            action: BrowserAction::Release,
        };
        let json = serde_json::to_string(&request).expect("a request encodes");
        assert_eq!(
            serde_json::from_str::<BrowserRequest>(&json).expect("it parses back"),
            request
        );
        for command in [
            BrowserCommand::Sync {
                revision,
                watching: true,
                driving: false,
            },
            BrowserCommand::Action {
                revision,
                action: BrowserAction::Stop,
            },
        ] {
            let json = serde_json::to_string(&command).expect("a command encodes");
            assert_eq!(
                serde_json::from_str::<BrowserCommand>(&json).expect("it parses back"),
                command
            );
        }
        for report in [
            BrowserReport::State {
                revision,
                phase: BrowserPhase::Driving,
            },
            BrowserReport::Picture {
                revision,
                jpeg: "aGVsbG8".to_owned(),
            },
        ] {
            let json = serde_json::to_string(&report).expect("a report encodes");
            assert_eq!(
                serde_json::from_str::<BrowserReport>(&json).expect("it parses back"),
                report
            );
        }
        for phase in [
            BrowserPhase::Off,
            BrowserPhase::Starting,
            BrowserPhase::Watching,
            BrowserPhase::Taking,
            BrowserPhase::Driving,
            BrowserPhase::Releasing,
            BrowserPhase::Stopping,
            BrowserPhase::Failed,
        ] {
            let json = serde_json::to_string(&phase).expect("a phase encodes");
            assert_eq!(
                serde_json::from_str::<BrowserPhase>(&json).expect("it parses back"),
                phase
            );
        }
    }

    #[test]
    fn browser_wire_debug_never_quotes_the_private_halves() {
        let revision = WorkdirRequestId::generate();
        let input = BrowserAction::Input {
            events: vec![DesktopInputEvent::Key {
                code: "KeyW".to_owned(),
                key: "w".to_owned(),
                pressed: true,
            }],
        };
        // The keystroke's code is the private half: Debug may name the
        // action but must never carry it.
        let debug = format!("{input:?}");
        assert!(!debug.contains("KeyW"), "Debug leaked the key: {debug}");
        assert_eq!(debug, "BrowserAction::Input(private)");
        let command = BrowserCommand::Action {
            revision,
            action: input,
        };
        let debug = format!("{command:?}");
        assert!(!debug.contains("KeyW"), "Debug leaked the key: {debug}");
        let report = BrowserReport::Picture {
            revision,
            jpeg: "the-screen-itself".to_owned(),
        };
        let debug = format!("{report:?}");
        assert!(
            !debug.contains("the-screen-itself"),
            "Debug leaked the screen: {debug}"
        );
        let request = BrowserRequest {
            watcher: WorkdirRequestId::generate(),
            revision,
            action: BrowserAction::Input {
                events: vec![DesktopInputEvent::Move { x: 9, y: 9 }],
            },
        };
        let debug = format!("{request:?}");
        assert_eq!(debug.matches("private").count(), 1, "{debug}");
    }

    #[test]
    fn unknown_browser_kinds_are_refused() {
        assert!(
            serde_json::from_str::<BrowserAction>(r#"{"kind":"guess"}"#).is_err(),
            "a made-up action kind refused"
        );
        assert!(
            serde_json::from_str::<BrowserReport>(r#"{"kind":"guess"}"#).is_err(),
            "a made-up report kind refused"
        );
        assert!(
            serde_json::from_str::<BrowserCommand>(r#"{"kind":"guess"}"#).is_err(),
            "a made-up command kind refused"
        );
    }
}
