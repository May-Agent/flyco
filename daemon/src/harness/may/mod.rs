//! The May harness: `flycod` supervises the session's own `may daemon`
//! and speaks its unix-socket REST API — never `may acp`.
//!
//! The model gateway holds the credential — May's `provider.flyco` is
//! configured against the loopback origin — and the daemon's own event
//! stream, turns, interactions and checkpoints are the whole interface.
//! A `may` child runs as the session's agent user under a dedicated
//! `HOME` (`/var/lib/flyco/may-home`) — its `config.toml`, `history.db`
//! and skills all live beneath it — and every file inside that home is
//! written by that uid through May or an isolated helper, never by a root
//! that followed a link the agent could have swapped.

mod access;
mod automation;
mod bots;
pub(crate) mod browser;
mod checkpoint;
mod client;
mod connections;
mod diagnostics;
mod events;
mod library;
mod peers;
mod profiles;
mod rules;
mod secrets;
mod settings;
mod ssh;
mod turns;
mod work;
mod workspace;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use flyco_core::harness::ModelOption;
use flyco_core::id::ApprovalId;
use flyco_core::may::{MayAction, MayReply, MayRestoredAttachment};
use flyco_core::may::{MayExecution, MayModes};
use flyco_core::{HarnessEvent, ModelChoice, PermissionMode};
use futures_util::StreamExt as _;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};

use crate::config::{MayConfig, MayGateway};
use crate::control::rest::{ControlApi as _, ControlApiError, HttpControlApi};
use crate::harness::{SessionOutput, StartRequest, Started, ToolApproval};
use crate::mount::Mount;
use crate::privilege::{AgentUser, chown_path, write_agent_file};

use client::MayClient;
use events::Frame;

/// The May binary the installer provisions.
const MAY_BIN: &str = flyco_provider::flycod::MAY_BIN;

/// The channel depth every driver channel shares — deep enough that one
/// burst of stream events never stalls the loop, shallow enough that a
/// stuck producer is noticed.
const CHANNEL_DEPTH: usize = 32;

/// How long the daemon has to bind its socket and answer before startup
/// is declared failed.
const STARTUP_BUDGET: Duration = Duration::from_secs(15);

/// The reconnect ladder's cap after an event stream dies.
const RECONNECT_ATTEMPTS: u32 = 10;

/// How long an event stream must stay open before the reconnect ladder
/// resets — a stream that dies sooner climbs instead of resetting.
const STREAM_STABLE: Duration = Duration::from_secs(10);

/// A burst of work-surface frames coalesces into one invalidation after
/// this quiet — a job burst is one refresh, never one per frame.
const WORK_DEBOUNCE: Duration = Duration::from_millis(400);

/// How many times the auxiliary swarm stream reconnects before giving
/// up — its loss ends board invalidations, never the session.
const SWARM_RECONNECT_ATTEMPTS: u32 = 5;

/// Why a May session cannot run or continue.
#[derive(Debug, thiserror::Error)]
pub enum MayError {
    /// The session's own daemon could not be spawned, reached or kept
    /// alive.
    #[error("{context}: {source}")]
    Daemon {
        /// Which step failed.
        context: &'static str,
        /// What the OS said.
        #[source]
        source: std::io::Error,
    },
    /// The daemon answered with a non-success status. The body is never
    /// read — it is free-form and this surface never logs it.
    #[error("{context}: the session's daemon answered {status}")]
    Upstream {
        /// Which endpoint refused.
        context: &'static str,
        /// The status it gave.
        status: hyper::StatusCode,
    },
    /// The call outlived its whole budget — connect, headers and body
    /// share one deadline, so the room's own wait is what bounds a
    /// generation.
    #[error("{context}: the session's daemon took too long to answer")]
    TimedOut {
        /// Which call ran out.
        context: &'static str,
    },
    /// A body or frame did not parse.
    #[error("{context}: {source}")]
    Malformed {
        /// What failed to parse.
        context: &'static str,
        /// The serde error.
        #[source]
        source: serde_json::Error,
    },
    /// The daemon spoke outside the protocol this driver understands —
    /// a frame for another session, a `tool_start` with unparseable
    /// arguments.
    #[error("{0}")]
    Protocol(String),
    /// The SSE connection itself broke.
    #[error("{0}")]
    Stream(String),
    /// A provisioning precondition the gateway launcher promised — a
    /// `[gateway]` binding, a model — was missing.
    #[error("{0}")]
    Config(&'static str),
    /// An operation the May session does not offer — a model swap on a
    /// gateway-bound session, a non-default permission mode.
    #[error("{0}")]
    Unsupported(&'static str),
    /// The control plane refused or could not be reached during a
    /// checkpoint read or write.
    #[error("the checkpoint stream could not reach the control plane: {0}")]
    Control(#[source] crate::control::rest::ControlApiError),
    /// The command channel closed before its answer — the driver is
    /// gone.
    #[error("the session's driver stopped")]
    Stopped,
    /// A child or file operation reported something without a cleaner
    /// name.
    #[error("{0}")]
    Internal(String),
}

/// The session's May driver: spawned daemon, unix-socket client and the
/// checkpoint stream the control plane carries between machines.
#[derive(Debug)]
pub struct MayHarness {
    config: MayConfig,
    mount: Mount,
    agent: Option<AgentUser>,
    api: Option<HttpControlApi>,
    /// A completed handoff's view, when the session is a local native
    /// resume — the uploaded transcript the open imports.
    handoff: Option<flyco_core::HandoffView>,
}

impl MayHarness {
    /// `api` carries the checkpoint stream; the May harness only ever
    /// runs behind a control plane, but a test may drive it without.
    #[must_use]
    pub const fn new(
        config: MayConfig,
        mount: Mount,
        agent: Option<AgentUser>,
        api: Option<HttpControlApi>,
    ) -> Self {
        Self {
            config,
            mount,
            agent,
            api,
            handoff: None,
        }
    }

    /// The handoff a local native resume carries — read once, at open,
    /// never when a recorded resume id already names the conversation.
    #[must_use]
    pub fn with_handoff(mut self, handoff: Option<flyco_core::HandoffView>) -> Self {
        self.handoff = handoff;
        self
    }
}

impl crate::harness::Harness for MayHarness {
    type Session = MaySession;
    type Error = MayError;

    #[expect(
        clippy::too_many_lines,
        reason = "open, stream subscribe and driver construction read as one table"
    )]
    async fn start(self, request: StartRequest) -> Result<Started<MaySession>, MayError> {
        let gateway = self.config.gateway.clone().ok_or(MayError::Config(
            "a may session runs only on a model gateway",
        ))?;
        let model = self
            .config
            .model
            .clone()
            .ok_or(MayError::Config("a may session requires a model"))?;
        let home = gateway.home.clone();

        provision_home(&home, &self.mount, &gateway, &model, self.agent.as_ref()).await?;
        #[cfg(test)]
        let child = spawn_daemon(&home, self.config.program.as_deref(), self.agent.as_ref())?;
        #[cfg(not(test))]
        let child = spawn_daemon(&home, None, self.agent.as_ref())?;
        #[cfg(test)]
        let socket = self
            .config
            .socket
            .clone()
            .unwrap_or_else(|| MayClient::socket_in(&home));
        #[cfg(not(test))]
        let socket = MayClient::socket_in(&home);
        let client = MayClient::new(socket);
        wait_ready(&client).await?;

        // A handoff's view must be May's own completed transcript — a
        // row this session cannot trust is a failed open, never a
        // skipped import. The recorded resume id still wins below.
        if let Some(view) = &self.handoff
            && (view.harness != flyco_core::HarnessKind::May || !view.has_transcript)
        {
            return Err(MayError::Protocol(
                "a May session's completed handoff is not a May transcript".to_owned(),
            ));
        }
        let restore = RestoreHome {
            home: &home,
            agent: self.agent.as_ref(),
            api: self.api.as_ref(),
        };
        let (opened, import_seq, import_files) =
            if let (Some(view), None) = (&self.handoff, &request.resume_session_id) {
                let imported = import_handoff(
                    &client,
                    &request,
                    &model,
                    self.config.effort.as_deref(),
                    &gateway.provider.models(),
                    restore,
                    view,
                )
                .await?;
                (imported.session, Some(imported.seq), imported.files)
            } else {
                (
                    open_session(
                        &client,
                        &request,
                        &model,
                        self.config.effort.as_deref(),
                        &gateway.provider.models(),
                        restore,
                    )
                    .await?,
                    None,
                    checkpoint::FileIndex::new(),
                )
            };
        // Every handoff open — fresh import, checkpoint-won restore or
        // recorded-id reattach — syncs the client's timeline when the
        // destination is quiet. A busy recorded session keeps its real
        // approvals instead; a fresh restore that answers busy is the
        // runtime disagreeing with its own rows — a failed open.
        let handoff_prompts = if self.handoff.is_some() {
            match opened
                .runtime
                .as_ref()
                .map(|runtime| runtime.state.as_str())
            {
                Some("idle") => Some(
                    checkpoint::history_state(&home, &opened.id, None, self.agent.as_ref())
                        .await?
                        .prompts,
                ),
                _ if import_seq.is_some() => {
                    return Err(MayError::Protocol(
                        "the restored session came up busy before its first turn".to_owned(),
                    ));
                }
                _ => None,
            }
        } else {
            None
        };
        // The stream subscribes before `Started` leaves — a turn that
        // begins against an unsubscribed session has already lost its
        // opening events.
        let stream = client.events(&opened.id, opened.cursor.as_deref()).await?;
        // The native gate opens at the state the control plane left it —
        // the local watch already holds it.
        let paused = *gateway.paused.borrow();
        client.set_budget_paused(paused).await?;
        let session_id = opened.id.clone();
        let cursor = opened.cursor.clone();
        let initial_runtime = opened.runtime;

        let (commands, inbox) = mpsc::channel(CHANNEL_DEPTH);
        let command_tx = commands.clone();
        let (outputs, output_rx) = mpsc::channel(CHANNEL_DEPTH);
        let (restored_tx, _restored_rx) = watch::channel::<Vec<turns::RestoreHandle>>(Vec::new());
        let actions_restored = restored_tx.clone();
        let actions_home = home.clone();
        let driver = Driver {
            client: client.clone(),
            session: session_id.clone(),
            home,
            agent: self.agent.clone(),
            api: self.api.clone(),
            outputs,
            child,
            stream: Box::pin(stream),
            cursor,
            running: false,
            active_turn: None,
            turn_stats: events::TurnStats::default(),
            approvals: HashMap::new(),
            seen_interactions: HashMap::new(),
            questions_sig: None,
            queue_sig: None,
            last_runtime_state: None,
            models: gateway.provider.models(),
            last_modes: None,
            checkpoint_seq: import_seq,
            checkpoint_digest: None,
            checkpoint_files: import_files,
            control_wait: None,
            checkpoint_dirty: false,
            initial_runtime,
            stream_opened: None,
            reconnect_attempt: 0,
            work_marks: HashMap::new(),
            work_dirty: 0,
            work_dirty_at: None,
            restored: restored_tx,
            last_reset: None,
            gap_snapshot: None,
            gap_through: None,
            awaiting_start_after_gap: false,
            handoff_prompts,
            swarm_stream: None,
            swarm_pending: None,
            swarm_sig: None,
            sleep_sig: None,
            bots_sig: None,
            swarm_attempt: 0,
            swarm_opened_at: None,
            swarm_retry_at: None,
        };
        tokio::spawn(driver.run(inbox));
        Ok(Started {
            session: MaySession {
                commands,
                daemon_session: session_id.clone(),
                actions: MayActions {
                    client,
                    mounted: connections::Mounted::new(&self.mount),
                    provider: gateway.provider,
                    session: session_id,
                    models: gateway.provider.models(),
                    instance: uuid::Uuid::new_v4().to_string(),
                    secret_binding: secrets::Binding::new(),
                    write_gate: std::sync::Arc::new(tokio::sync::Mutex::new(())),
                    command_tx,
                    home: actions_home,
                    agent: self.agent.clone(),
                    restored: actions_restored,
                    budget: gateway.paused.clone(),
                    gateway_port: url::Url::parse(&gateway.origin)
                        .ok()
                        .and_then(|origin| origin.port_or_known_default()),
                },
            },
            outputs: output_rx,
        })
    }
}

/// The control handle of a running May session.
#[derive(Debug, Clone)]
pub struct MaySession {
    commands: mpsc::Sender<Command>,
    /// The id the May daemon issued — the recorded id when it knew the
    /// session, the fresh one when a checkpoint was restored under a new
    /// id. What `config.resume_session_id` and the TUI's `may resume`
    /// should carry.
    daemon_session: String,
    /// The side-channel actions bound to the opened session.
    actions: MayActions,
}

/// The session's side actions — `btw`/`progress`/`recap`/`usage`/
/// `context-dump`/`compact` — bound to the session the driver opened.
///
/// These go straight to the daemon's REST API rather than through the
/// driver's command channel: they answer an HTTP request the control
/// plane is holding open, not work the session must serialize with.
#[derive(Debug, Clone)]
pub struct MayActions {
    /// The account bound at launch, independent of May's local provider ID.
    provider: flyco_core::ModelProvider,
    /// Source identities only, not the mounted server credentials.
    mounted: connections::Mounted,
    /// The session-local daemon client.
    client: MayClient,
    /// The daemon's own session id.
    session: String,
    /// The models the bound account may run — the catalog companion
    /// roles (`fusion`, `truman`) and model switches validate against.
    models: Vec<ModelOption>,
    /// The per-open instance work targets' identities are bound to —
    /// fresh on every open so a target minted by a former open is
    /// always stale.
    instance: String,
    /// Never shared with clients, unlike some work identities.
    secret_binding: secrets::Binding,
    /// The one gate serializing task saves against plan changes — a
    /// `/tasks` PUT echoes the plan it read, so the read-modify-write
    /// must be atomic with the mode PATCH.
    write_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// The driver's command channel — a successful task save posts its
    /// flush here so the checkpoint write stays driver-side.
    command_tx: mpsc::Sender<Command>,
    /// The May home — `history_state` reads this session's row out of
    /// its `history.db`.
    home: PathBuf,
    /// The session's agent user — the helper runs as it.
    agent: Option<AgentUser>,
    /// The rewind's recovered attachment handles — `send_turn` reads
    /// and spends them; the driver replaces on a landed rewind.
    restored: watch::Sender<Vec<turns::RestoreHandle>>,
    /// The gateway's budget gate — the control plane's pause/raise,
    /// shared with the listener so a flip reaches both surfaces.
    budget: watch::Sender<bool>,
    /// The port the model gateway serves — reserved from tunnels and
    /// navigations the browser relay drives, so a page can never be
    /// aimed back at the session's own credentials endpoint.
    gateway_port: Option<u16>,
}

impl MayActions {
    /// Whether the budget gate is shut — the wire reads it on attach,
    /// the workspace refuses new actions while it stands.
    pub(crate) fn budget_paused(&self) -> bool {
        *self.budget.borrow()
    }

    /// The daemon's own session id — the id takeover and session-scoped
    /// calls carry.
    pub(crate) fn session(&self) -> &str {
        &self.session
    }

    /// The session-local daemon client — the browser relay's calls go
    /// through it the same as the actions'.
    pub(crate) const fn client(&self) -> &MayClient {
        &self.client
    }

    /// The gateway's port, when the origin names one — reserved from
    /// tunnels and navigations the browser relay drives.
    pub(crate) const fn gateway_port(&self) -> Option<u16> {
        self.gateway_port
    }

    /// The local half of the gate — the gateway listener and every
    /// action see the flip at once. Only a change sends.
    fn gate(&self, paused: bool) {
        self.budget.send_if_modified(|value| {
            if *value == paused {
                return false;
            }
            *value = paused;
            true
        });
    }

    /// Moves the budget gate on the daemon and locally. A pause drops
    /// the local gate FIRST so nothing new enters while the daemon
    /// catches up; an unpause releases the local gate only after the
    /// daemon's ack — a failed notify never reopens it.
    pub(crate) async fn set_budget_paused(&self, paused: bool) -> Result<(), MayError> {
        if paused {
            self.gate(true);
            return self.client.set_budget_paused(true).await;
        }
        self.client.set_budget_paused(false).await?;
        self.gate(false);
        Ok(())
    }

    /// The work surface this open's identities are bound to.
    fn work(&self) -> work::WorkContext {
        work::WorkContext {
            client: self.client.clone(),
            session: self.session.clone(),
            instance: self.instance.clone(),
            write_gate: std::sync::Arc::clone(&self.write_gate),
            command_tx: self.command_tx.clone(),
            budget: self.budget.clone(),
        }
    }
}

impl MayActions {
    /// Runs one [`MayAction`] against the session's daemon.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or fails the call.
    pub async fn perform(&self, action: &MayAction) -> Result<MayReply, MayError> {
        self.perform_inner(action, None).await
    }

    /// [`perform`](Self::perform) plus the session's workspace — the
    /// caller hands the workspace it already owns so a `SendTurn`'s
    /// `@` mention reads only what it would read.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the daemon refuses or fails the call.
    pub async fn perform_with_workspace(
        &self,
        action: &MayAction,
        workspace: crate::workdir::Workspace,
    ) -> Result<MayReply, MayError> {
        self.perform_inner(action, Some(workspace)).await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dispatches every MayAction variant's call in one match"
    )]
    async fn perform_inner(
        &self,
        action: &MayAction,
        workspace: Option<crate::workdir::Workspace>,
    ) -> Result<MayReply, MayError> {
        if *self.budget.borrow() {
            return Ok(MayReply::refused(
                "the session is budget-paused — its model gateway is shut",
            ));
        }
        Ok(match action {
            MayAction::Btw { question } => MayReply::Btw {
                answer: self.client.btw(&self.session, question).await?.answer,
            },
            MayAction::Progress => {
                let r = self.client.progress(&self.session).await?;
                MayReply::Progress {
                    done: r.done,
                    total: r.total,
                    waiting_to_land: r.waiting_to_land,
                    waiting_on_other: r.waiting_on_other,
                    not_started: r.not_started,
                    waiting_on_user: r.waiting_on_user,
                }
            }
            MayAction::Recap => MayReply::Recap {
                started: self.client.recap(&self.session).await?.started,
            },
            MayAction::Usage => {
                let report = self.client.usage(&self.session).await?;
                // A report naming another session means the daemon's own
                // routing slipped — refuse it, never report it.
                if report.session_id != self.session {
                    return Err(MayError::Protocol(
                        "the session's daemon reported usage for a different session".to_owned(),
                    ));
                }
                MayReply::Usage {
                    report: report.try_into()?,
                }
            }
            MayAction::Context => {
                let report = self.client.context_report(&self.session).await?;
                MayReply::Context {
                    usage: events::context_usage(&report),
                }
            }
            MayAction::ContextDump => {
                let r = self.client.context_dump(&self.session).await?;
                // The daemon writes the dump under the session's
                // `outputs/` — read it back through the preview route,
                // which serves exactly that prefix and nothing else.
                let relative = dump_relative(&r.path).ok_or_else(|| {
                    MayError::Protocol(format!(
                        "the context dump was written outside the session's outputs ({})",
                        r.path
                    ))
                })?;
                let text = self.client.output_preview(&self.session, &relative).await?;
                MayReply::ContextDump {
                    path: r.path,
                    message_count: r.message_count,
                    text,
                }
            }
            MayAction::Compact { focus } => {
                let r = self
                    .client
                    .compact_with_focus(&self.session, focus.as_deref())
                    .await?;
                MayReply::Compact {
                    compacted: r.compacted,
                    messages_compacted: r.messages_compacted,
                    messages_remaining: r.messages_remaining,
                    summary: r.summary,
                }
            }
            MayAction::Modes => MayReply::Modes {
                state: self.client.modes(&self.session).await?,
            },
            // A plan change and a tasks save share the plan field — the
            // session's write gate spans check and write for both.
            MayAction::SetPlan { plan } => {
                let _gate = self.write_gate.lock().await;
                MayReply::Modes {
                    state: self
                        .patch_modes(client::SessionPatch {
                            plan_state: Some(*plan),
                            ..client::SessionPatch::default()
                        })
                        .await?,
                }
            }
            MayAction::SetExecution { execution } => {
                self.check_execution(execution)?;
                MayReply::Modes {
                    state: self
                        .patch_modes(client::SessionPatch {
                            execution_mode: Some(execution.clone()),
                            ..client::SessionPatch::default()
                        })
                        .await?,
                }
            }
            MayAction::SetTruman { truman } => {
                if let Some(truman) = truman {
                    self.check_truman(truman)?;
                }
                // disabling is `truman: null` — a blank premise is not it
                MayReply::Modes {
                    state: self
                        .patch_modes(client::SessionPatch {
                            truman: Some(truman.clone()),
                            ..client::SessionPatch::default()
                        })
                        .await?,
                }
            }
            MayAction::DisableMemory => MayReply::Modes {
                state: self
                    .patch_modes(client::SessionPatch {
                        memory_off: Some(true),
                        ..client::SessionPatch::default()
                    })
                    .await?,
            },
            // Unattended approvals are flyco's policy boundary: May
            // grants them without asking, so the driver refuses before
            // the wire. Disabling is state, never the boundary.
            MayAction::SetYolo { enabled: true } => MayReply::Refused {
                message: "unattended approvals are managed by flyco — this session always asks"
                    .to_owned(),
            },
            MayAction::SetYolo { enabled: false } => MayReply::Modes {
                state: self
                    .patch_modes(client::SessionPatch {
                        yolo: Some(false),
                        ..client::SessionPatch::default()
                    })
                    .await?,
            },
            // The work surface — every verb validates its target against
            // a fresh snapshot inside `work::perform`.
            MayAction::Background
            | MayAction::ReadOutput { .. }
            | MayAction::KillJob { .. }
            | MayAction::CancelSubagent { .. }
            | MayAction::Tasks
            | MayAction::SaveTasks { .. }
            | MayAction::Repositories
            | MayAction::ReviewPr { .. }
            | MayAction::Swarm
            | MayAction::Questions
            | MayAction::AnswerQuestions { .. } => work::perform(&self.work(), action).await?,
            MayAction::Profiles { profile } => {
                profiles::view(&self.work(), profile.as_deref()).await?
            }
            MayAction::Workspace { request } => {
                workspace::perform(self, request, workspace.as_ref()).await?
            }
            MayAction::EditProfiles {
                profile,
                revision,
                change,
            } => profiles::edit(&self.work(), profile, revision, change).await?,
            MayAction::Queue => turns::queue(&self.work()).await?,
            MayAction::SendTurn {
                mode,
                content,
                attachments,
            } => {
                turns::send_turn(
                    &self.work(),
                    *mode,
                    content,
                    attachments,
                    workspace,
                    &self.restored,
                )
                .await?
            }
            MayAction::RemoveQueued { target } => {
                turns::remove_queued(&self.work(), target).await?
            }
            MayAction::History { before } => self.history(before.as_deref()).await?,
            MayAction::SetArchived { archived, revision } => {
                self.set_archived(*archived, revision).await?
            }
            MayAction::Rewind { entry_id, revision } => self.rewind(entry_id, revision).await?,
        })
    }

    /// The stored conversation one page at a time — the transcript and
    /// the session's archive-state row read together, so the view's
    /// revision is the state the page was actually read under.
    async fn history(&self, before: Option<&str>) -> Result<MayReply, MayError> {
        let work = self.work();
        // The state read comes FIRST — the page's head must be judged
        // against it, so the revision can never be minted from a state
        // newer than the page it signs.
        let state =
            checkpoint::history_state(&self.home, &work.session, None, self.agent.as_ref()).await?;
        let page = turns::transcript_page(&work, before).await?;
        // A latest page whose newest row already sits past the state's
        // head means the two reads raced — refuse rather than mint a
        // revision out of two different moments.
        if before.is_none()
            && let Some(newest) = page
                .entries
                .last()
                .and_then(|entry| entry.id.parse::<i64>().ok())
        {
            match state.head {
                Some(head) if newest <= head => {}
                _ => {
                    return Ok(MayReply::refused(
                        "the history moved while it was read — refresh".to_owned(),
                    ));
                }
            }
        }
        turns::history_reply(&work, &page, &state)
    }

    /// `PATCH`es May's own `archived` flag — the History view's revision
    /// must be the state's own first: a panel quoting an old one never
    /// writes over a newer view.
    async fn set_archived(&self, archived: bool, revision: &str) -> Result<MayReply, MayError> {
        let _gate = self.write_gate.lock().await;
        let state =
            checkpoint::history_state(&self.home, &self.session, None, self.agent.as_ref()).await?;
        if state.revision(&self.instance, &self.session) != revision {
            return Ok(MayReply::refused(
                "the history view changed — refresh it before archiving".to_owned(),
            ));
        }
        if state.archived != archived {
            // Unpinning and folder cleanup are May's own side effects —
            // the native PATCH settles them or refuses the write.
            let patch = client::SessionPatch {
                archived: Some(archived),
                // Archiving a session lifts it out of any folder — the
                // explicit null keeps May from refusing the pair.
                folder_id: archived.then_some(None),
                ..client::SessionPatch::default()
            };
            self.client.patch_session(&self.session, &patch).await?;
            // The flag must read back as asked — a PATCH that answered
            // 200 without settling it is a protocol failure.
            let after =
                checkpoint::history_state(&self.home, &self.session, None, self.agent.as_ref())
                    .await?;
            if after.archived != archived {
                return Err(MayError::Protocol(
                    "the archive flag did not read back as asked".to_owned(),
                ));
            }
            // The driver's own flush — the checkpoint dump carries the
            // flag and the History view wants a refresh.
            let (ack, landed) = tokio::sync::oneshot::channel();
            self.command_tx
                .send(Command::ArchiveChanged { ack })
                .await
                .map_err(|_| MayError::Stopped)?;
            landed
                .await
                .map_err(|_| MayError::Stopped)?
                .map_err(|error| {
                    MayError::Protocol(format!("the archive flag did not checkpoint: {error}"))
                })?;
        }
        self.history(None).await
    }

    /// `MayAction::Rewind` — the whole move runs on the driver's own
    /// task (the stream's reset confirms a committed POST), under the
    /// write gate a send takes so a rewind never interleaves with
    /// another write. The ack holds across send AND wait; a dropped
    /// driver answers `Err`, never a hang.
    async fn rewind(&self, entry_id: &str, revision: &str) -> Result<MayReply, MayError> {
        let _guard = self.write_gate.lock().await;
        let (ack, waiting) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(Command::Rewind {
                entry_id: entry_id.to_owned(),
                revision: revision.to_owned(),
                instance: self.instance.clone(),
                ack,
            })
            .await
            .map_err(|_| MayError::Stopped)?;
        waiting.await.map_err(|_| MayError::Stopped)?
    }

    /// `PATCH`es the session, then answers the modes the patched
    /// session's own response reports — the state actually in effect,
    /// verified field-by-field against what was asked.
    async fn patch_modes(&self, patch: client::SessionPatch) -> Result<MayModes, MayError> {
        let patched = self.client.patch_session(&self.session, &patch).await?;
        check_patch_readback(&patch, &patched)?;
        let Some(runtime) = patched.runtime else {
            return Err(MayError::Protocol(
                "the session PATCH answered without a runtime — the modes cannot be read back"
                    .to_owned(),
            ));
        };
        Ok(runtime.modes())
    }

    /// A Fusion sidekick model must be one the bound account may run,
    /// `flyco::<id>` qualified.
    fn check_execution(&self, execution: &MayExecution) -> Result<(), MayError> {
        if let MayExecution::Fusion { sidekick_model } = execution {
            self.companion_model(sidekick_model)?;
        }
        Ok(())
    }

    /// A Truman model must be one the bound account may run; an effort,
    /// one that model accepts.
    fn check_truman(&self, truman: &flyco_core::may::MayTruman) -> Result<(), MayError> {
        if truman.prompt.trim().is_empty() {
            return Err(MayError::Protocol(
                "a Truman premise must be a non-empty prompt".to_owned(),
            ));
        }
        flyco_core::may::check_may_companion(&self.models, &truman.model, truman.effort.as_deref())
            .map_err(|error| MayError::Protocol(error.to_string()))?;
        Ok(())
    }

    /// The catalog row a `flyco::<id>` companion selector names.
    fn companion_model(&self, selector: &str) -> Result<&ModelOption, MayError> {
        flyco_core::may::check_may_companion(&self.models, selector, None)
            .map_err(|error| MayError::Protocol(error.to_string()))
    }
}

/// The session a PATCH answered is checked field-by-field against the
/// patch that was sent — a daemon that silently kept an old value, or
/// one too old to know the field, fails closed instead of reporting the
/// previous state as the new one.
fn check_patch_readback(
    patch: &client::SessionPatch,
    session: &client::ApiSession,
) -> Result<(), MayError> {
    let refused = |field: &str| {
        MayError::Protocol(format!(
            "the session PATCH left `{field}` on a different value than asked"
        ))
    };
    if let Some(model) = &patch.model
        && session.model != *model
    {
        return Err(refused("model"));
    }
    if let Some(effort) = &patch.reasoning_effort
        && session.reasoning_effort != *effort
    {
        return Err(refused("reasoningEffort"));
    }
    let modes_fields = patch.plan_state.is_some()
        || patch.execution_mode.is_some()
        || patch.truman.is_some()
        || patch.memory_off.is_some()
        || patch.yolo.is_some();
    if !modes_fields {
        return Ok(());
    }
    let Some(runtime) = &session.runtime else {
        return Err(MayError::Protocol(
            "the session PATCH answered without a runtime — the modes cannot be read back"
                .to_owned(),
        ));
    };
    if let Some(plan) = patch.plan_state
        && runtime.plan_state != plan
    {
        return Err(refused("planState"));
    }
    if let Some(execution) = &patch.execution_mode
        && runtime.execution_mode != *execution
    {
        return Err(refused("executionMode"));
    }
    if let Some(truman) = &patch.truman
        && runtime.truman != *truman
    {
        return Err(refused("truman"));
    }
    if let Some(memory) = patch.memory_off
        && runtime.memory_off != memory
    {
        return Err(refused("memoryOff"));
    }
    if let Some(yolo) = patch.yolo
        && runtime.yolo != yolo
    {
        return Err(refused("yolo"));
    }
    Ok(())
}

/// The `outputs/…` path a dump's location names — the only shape the
/// preview route will serve, so a path outside it is refused, never
/// requested.
fn dump_relative(path: &str) -> Option<String> {
    let tail = if let Some(tail) = path.strip_prefix("outputs/") {
        tail
    } else {
        path.rsplit_once("/outputs/")?.1
    };
    if tail.is_empty() || tail.split('/').any(|part| part == "..") {
        return None;
    }
    Some(format!("outputs/{tail}"))
}

impl MaySession {
    /// The id May's daemon gave the session — fresh when the recorded
    /// id was unknown and a checkpoint was restored under a new one.
    #[must_use]
    pub fn daemon_session_id(&self) -> &str {
        &self.daemon_session
    }

    async fn ask(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<(), MayError>>) -> Command,
    ) -> Result<(), MayError> {
        let (ack, answer) = oneshot::channel();
        self.commands
            .send(make(ack))
            .await
            .map_err(|_| MayError::Stopped)?;
        answer.await.map_err(|_| MayError::Stopped)?
    }
}

impl crate::harness::HarnessSession for MaySession {
    type Error = MayError;

    async fn send_user_message(&self, text: String) -> Result<(), MayError> {
        self.ask(|ack| Command::UserMessage { text, ack }).await
    }

    async fn interrupt(&self) -> Result<(), MayError> {
        self.ask(|ack| Command::Interrupt { ack }).await
    }

    async fn flush(&self) -> Result<(), MayError> {
        self.ask(|ack| Command::Flush { ack }).await
    }

    async fn compact(&self) -> Result<(), MayError> {
        self.ask(|ack| Command::Compact { ack }).await
    }

    async fn context_usage(&self) -> Result<(), MayError> {
        self.ask(|ack| Command::ContextUsage { ack }).await
    }

    fn may_actions(&self) -> Option<MayActions> {
        Some(self.actions.clone())
    }

    async fn set_model(&self, model: ModelChoice) -> Result<(), MayError> {
        self.ask(|ack| Command::SetModel { model, ack }).await
    }

    async fn set_permission_mode(&self, mode: PermissionMode) -> Result<(), MayError> {
        self.ask(|ack| Command::SetPermissionMode { mode, ack })
            .await
    }

    async fn decide_approval(&self, approval: ToolApproval) -> Result<(), MayError> {
        self.ask(|ack| Command::Approval { approval, ack }).await
    }

    async fn shutdown(self) -> Result<(), MayError> {
        // The gate drops first — no model traffic survives the teardown.
        // A failed native notify still closes; the call is bounded.
        let _ = self.actions.set_budget_paused(true).await;
        self.ask(|ack| Command::Shutdown { ack }).await
    }
}

#[derive(Debug)]
enum Command {
    UserMessage {
        text: String,
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    Interrupt {
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    Flush {
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    Compact {
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    ContextUsage {
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    SetModel {
        model: ModelChoice,
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    SetPermissionMode {
        mode: PermissionMode,
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    Approval {
        approval: ToolApproval,
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    Shutdown {
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    /// A task-list save landed — the driver flushes the checkpoint and
    /// invalidates the work sections, never the action beside the loop.
    TasksSaved {
        /// Where the flush's outcome is sent back.
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    /// A profiles write landed — dirty the `Profiles` section.
    ProfilesChanged {
        /// Where the flush's outcome is sent back.
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    /// A bots write landed — dirty the `Bots` section only.
    BotsChanged {
        /// Where the flush's outcome is sent back.
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    /// An archive flag change landed — the History view moved and the
    /// checkpoint carries the flag.
    ArchiveChanged {
        /// Where the flush's outcome is sent back.
        ack: oneshot::Sender<Result<(), MayError>>,
    },
    /// `MayAction::Rewind` — the whole move runs on the driver: the
    /// stream's reset confirms a committed POST, and the caller's write
    /// gate serializes it against every other write.
    Rewind {
        /// The user row's decimal id the rewind takes.
        entry_id: String,
        /// The view's signed revision.
        revision: String,
        /// The open's instance — the revision is bound to it.
        instance: String,
        /// The one-shot the requester waits on.
        ack: oneshot::Sender<Result<MayReply, MayError>>,
    },
}

/// A `runtime.changed` wait turned into a flyco approval — which
/// interaction id it answers, and which kind it is.
struct PendingWait {
    interaction_id: String,
    kind: &'static str,
}

struct Driver {
    client: MayClient,
    session: String,
    home: PathBuf,
    agent: Option<AgentUser>,
    api: Option<HttpControlApi>,
    outputs: mpsc::Sender<SessionOutput>,
    child: tokio::process::Child,
    stream: client::EventStream,
    cursor: Option<String>,
    /// Whether a turn is believed running — `start` vs `steer` on the
    /// next user message.
    running: bool,
    /// The turn `session_turn` frames belong to, while one is open.
    active_turn: Option<String>,
    /// The open turn's usage so far — the latest `RequestEnded`'s stats
    /// and the daemon's context window; reset at every start and
    /// terminal, read only while `active_turn` matches.
    turn_stats: events::TurnStats,
    /// Interaction id → the approval that was minted for it.
    approvals: HashMap<ApprovalId, PendingWait>,
    /// Interaction ids already minted — `runtime.changed` repeats its
    /// waits on every poll item, and a wait is one approval, not one per
    /// sighting.
    seen_interactions: HashMap<String, ApprovalId>,
    /// The question sets the last runtime snapshot named — ids and
    /// contents hashed; a change emits one `MayQuestionsChanged`.
    questions_sig: Option<String>,
    /// The queue signature the last snapshot showed — a change
    /// invalidates the clients' queue panels.
    queue_sig: Option<String>,
    /// The last runtime state seen — a turn ending (`done`/`failed`
    /// alike) is when history grows.
    last_runtime_state: Option<String>,
    /// The models the bound account may run — the catalog `set_model`
    /// and the companion roles validate against, frozen at launch.
    models: Vec<ModelOption>,
    /// The modes the last runtime snapshot carried — a `runtime.changed`
    /// repeats them, so only a difference becomes a `MayModes` event.
    last_modes: Option<MayModes>,
    /// Next batch number on the checkpoint stream — `None` until the
    /// stream's batch count seeds it on the first upload.
    checkpoint_seq: Option<u64>,
    /// The sha2 digest of the last uploaded dump — an unchanged one
    /// never uploads twice.
    checkpoint_digest: Option<[u8; 32]>,
    /// The file digests the checkpoint stream already durably holds —
    /// a `flyco_file` record's bytes are sent only the first time.
    checkpoint_files: checkpoint::FileIndex,
    /// The cooldown a `429` latched — while it lasts a checkpoint
    /// write surfaces the exhaustion instead of spending requests.
    control_wait: Option<tokio::time::Instant>,
    /// A checkpoint is owed once the loop quiets — set on `done` and on
    /// `session_compaction`, flushed on `flush`/`shutdown`.
    checkpoint_dirty: bool,
    /// The last rewind's recovered attachment handles — minted for the
    /// client, consumed by `SendTurn`; `MayActions` holds the sender
    /// clone for reads and the spend.
    restored: watch::Sender<Vec<turns::RestoreHandle>>,
    /// The reset id last applied — the same indexed reset arriving
    /// twice (a replayed stream) does not double-emit `MayRewound`.
    last_reset: Option<String>,
    /// A resubscribe reported lost frames — `Some` while the gap is
    /// still restoring: the `(epoch, index)` cursor the latest
    /// `GET /api/sessions/{id}` carried, advancing only forward in its
    /// epoch. `None` once committed history has replaced the view.
    gap_snapshot: Option<(u64, u64)>,
    /// The `(epoch, index)` watermark the gap snapshot captured —
    /// re-delivered frames at or below it in its epoch are stale.
    gap_through: Option<(u64, u64)>,
    /// Committed history landed but May's `done`/`end` for the
    /// pre-gap turn can still arrive — orphan turn frames stay
    /// suppressed until a real `TurnStarted` or a real reset.
    awaiting_start_after_gap: bool,
    /// A handoff import's committed prompt count — the
    /// `MayHistorySynced` emitted once, right after `Started`, before
    /// the initial runtime lands. `None` on every ordinary open.
    handoff_prompts: Option<u64>,
    /// The runtime snapshot `GET /api/sessions/{id}` already carried —
    /// applied once at startup so waits pending before the subscribe
    /// are not skipped by `?after=`.
    initial_runtime: Option<events::RuntimeSnapshot>,
    /// When the current event stream opened — a stream that dies before
    /// it holds climbs the reconnect ladder instead of resetting it.
    stream_opened: Option<tokio::time::Instant>,
    /// The reconnect ladder's rung — reset only by a stream that held.
    reconnect_attempt: u32,
    /// Row key → the marker the work stream last showed for it; a
    /// repeated upsert with an unchanged marker is no change.
    work_marks: HashMap<String, String>,
    /// Section bits dirty and not yet announced — a burst coalesces.
    work_dirty: u16,
    /// When the next coalesced `MayWorkChanged` may fire.
    work_dirty_at: Option<tokio::time::Instant>,
    /// The daemon-wide swarm event stream — auxiliary, its loss only
    /// ends its own invalidations, never the session.
    swarm_stream: Option<client::EventStream>,
    /// A swarm subscribe in flight — spawned beside the loop so a slow
    /// `/api/events` open never stalls the session's own stream.
    swarm_pending: Option<tokio::task::JoinHandle<Result<client::EventStream, MayError>>>,
    /// The signature of the board our member sits on — group, epoch,
    /// max seq, and every member's id/address/activity; a replayed
    /// frame is a no-op, a membership or activity shift invalidates.
    swarm_sig: Option<work::WireSwarmBoard>,
    sleep_sig: Option<(bool, bool, u64)>,
    /// Last bot frame's dedupe digest — never the payload.
    bots_sig: Option<String>,
    /// The swarm stream's own reconnect rung — bounded, independent of
    /// the session stream's ladder.
    swarm_attempt: u32,
    /// When the swarm stream last opened — a stream that HELD
    /// `STREAM_STABLE` resets the ladder on its end; an early end and a
    /// failed open count an attempt each.
    swarm_opened_at: Option<tokio::time::Instant>,
    /// When the swarm stream may be retried next — dead until the first
    /// failure.
    swarm_retry_at: Option<tokio::time::Instant>,
}

impl Driver {
    #[expect(
        clippy::too_many_lines,
        reason = "the loop's whole select is one polling surface"
    )]
    async fn run(mut self, mut inbox: mpsc::Receiver<Command>) {
        if !emit(
            &self.outputs,
            SessionOutput::Started {
                session_id: self.session.clone(),
            },
        )
        .await
        {
            return;
        }
        // A handoff import's sync marker — after `Started`, before any
        // runtime or questions land, so the client's timeline replays
        // the committed history this open brought.
        if let Some(retained_prompts) = self.handoff_prompts.take()
            && !emit(
                &self.outputs,
                SessionOutput::Event {
                    event: HarnessEvent::MayHistorySynced { retained_prompts },
                },
            )
            .await
        {
            return;
        }
        // Pending waits already queued before the subscribe — the
        // `?after=` cursor would have skipped them, so the snapshot the
        // session read carried applies first.
        if let Some(runtime) = self.initial_runtime.take() {
            let changed = events::RuntimeChanged {
                session_id: self.session.clone(),
                runtime,
            };
            if let Err(error) = self.runtime_changed(&changed).await {
                let _ = emit(
                    &self.outputs,
                    SessionOutput::Fatal {
                        error: error.to_string(),
                    },
                )
                .await;
                self.child.start_kill().ok();
                let _ = self.child.wait().await;
                return;
            }
        }
        // The swarm board stream is auxiliary: subscribed once, never
        // essential — its failure must not stop the session's own loop.
        self.swarm_subscribe();
        loop {
            let swarm_frame = async {
                match self.swarm_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            };
            let work_fire = async {
                match self.work_dirty_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            let swarm_retry = async {
                match self.swarm_retry_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = work_fire => {
                    self.flush_work_dirty().await;
                }
                () = swarm_retry => {
                    self.swarm_retry_at = None;
                    self.swarm_subscribe();
                }
                joined = async {
                    match self.swarm_pending.as_mut() {
                        Some(pending) => pending.await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.swarm_pending = None;
                    match joined {
                        Ok(Ok(stream)) => self.swarm_opened(stream),
                        // A failed open counts the attempt the kick
                        // took and backs off — the session runs on.
                        Ok(Err(_)) | Err(_) => self.swarm_retry(),
                    }
                }
                frame = swarm_frame => {
                    match frame {
                        Some(Ok(event)) => {
                            self.swarm_frame(&event);
                        }
                        Some(Err(_)) | None => {
                            self.swarm_ended();
                        }
                    }
                }
                command = inbox.recv() => {
                    match command {
                        Some(command) => {
                            if !self.command(command).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                frame = self.stream.next() => {
                    match frame {
                        Some(Ok(event)) => {
                            if !self.accept_cursor(&event) {
                                continue;
                            }
                            if let Err(error) = self.frame(event).await {
                                let _ = emit(&self.outputs, SessionOutput::Fatal {
                                    error: error.to_string(),
                                }).await;
                                break;
                            }
                        }
                        Some(Err(error)) => {
                            if !self.reconnect().await {
                                let _ = emit(&self.outputs, SessionOutput::Fatal {
                                    error: format!("the session's event stream broke: {error}"),
                                }).await;
                                break;
                            }
                        }
                        None => {
                            if !self.reconnect().await {
                                let _ = emit(&self.outputs, SessionOutput::Fatal {
                                    error: "the session's event stream ended".to_owned(),
                                }).await;
                                break;
                            }
                        }
                    }
                }
                exit = self.child.wait() => {
                    let _ = emit(&self.outputs, SessionOutput::Fatal {
                        error: match exit {
                            Ok(status) => format!("the session's daemon exited ({status})"),
                            Err(error) => format!("the session's daemon could not be waited on: {error}"),
                        },
                    }).await;
                    break;
                }
            }
        }
        // The channel closed or the driver gave up — reap the child so a
        // daemon never outlives the session it served.
        self.child.start_kill().ok();
        let _ = self.child.wait().await;
    }

    /// One command's dispatch; `false` ends the loop.
    async fn command(&mut self, command: Command) -> bool {
        match command {
            Command::UserMessage { text, ack } => {
                let result = self.user_message(text).await;
                let _ = ack.send(result);
            }
            Command::Interrupt { ack } => {
                let _ = ack.send(self.client.interrupt(&self.session).await);
            }
            Command::Flush { ack } => {
                let _ = ack.send(self.snapshot_checkpoint().await);
            }
            Command::Compact { ack } => {
                // The POST only asks for the compaction — the applied
                // `session_compaction` frame is what emits the event
                // and takes the checkpoint.
                let _ = ack.send(self.client.compact(&self.session).await);
            }
            Command::ContextUsage { ack } => {
                let result = async {
                    let report = self.client.context_report(&self.session).await?;
                    emit(
                        &self.outputs,
                        SessionOutput::Event {
                            event: HarnessEvent::ContextUsage {
                                usage: events::context_usage(&report),
                            },
                        },
                    )
                    .await;
                    Ok(())
                }
                .await;
                let _ = ack.send(result);
            }
            Command::SetModel { model, ack } => {
                let result = self.set_model(&model).await;
                let _ = ack.send(result);
            }
            Command::SetPermissionMode { mode, ack } => {
                let _ = ack.send(match mode {
                    PermissionMode::Default => Ok(()),
                    _ => Err(MayError::Unsupported(
                        "a may session runs only under the default permission mode",
                    )),
                });
            }
            Command::Approval { approval, ack } => {
                let _ = ack.send(self.approval(approval).await);
            }
            Command::Shutdown { ack } => {
                let _ = ack.send(self.shutdown().await);
                return false;
            }
            Command::TasksSaved { ack } => {
                let _ = ack.send(self.tasks_saved().await);
            }
            Command::ProfilesChanged { ack } => {
                self.profiles_changed();
                let _ = ack.send(Ok(()));
            }
            Command::BotsChanged { ack } => {
                self.work_dirty |= events::sections::BOTS;
                self.work_dirty_at
                    .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
                let _ = ack.send(Ok(()));
            }
            Command::ArchiveChanged { ack } => {
                let _ = ack.send(self.archive_changed().await);
            }
            Command::Rewind {
                entry_id,
                revision,
                instance,
                ack,
            } => {
                if !ack.is_closed() {
                    let _ = ack.send(self.rewind(&entry_id, &revision, &instance).await);
                }
            }
        }
        true
    }

    /// A user message always starts or steers a turn — a pending
    /// question set is answered through the questions surface, never
    /// by swallowing chat.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&self would require Driver: Sync — its event streams are not — and the spawned loop must stay Send"
    )]
    async fn user_message(&mut self, text: String) -> Result<(), MayError> {
        self.client
            .post_turn(&self.session, &text, self.running)
            .await
    }

    /// `decide_approval` → `POST /api/interactions/{id}`.
    async fn approval(&mut self, approval: ToolApproval) -> Result<(), MayError> {
        let Some(wait) = self.approvals.remove(&approval.id()) else {
            return Err(MayError::Unsupported(
                "the approval is no longer waiting — the session moved on",
            ));
        };
        let approved = matches!(approval, ToolApproval::Allow { .. });
        let body = serde_json::json!({
            "kind": wait.kind,
            "approved": approved,
        });
        self.client
            .respond_interaction(&wait.interaction_id, &body)
            .await
    }

    /// A `runtime.changed` diff: raise approvals for fresh waits, drop
    /// the ones that resolved, and open the ask-user state machine when
    /// a question lands.
    #[expect(
        clippy::too_many_lines,
        reason = "every wait and signature the runtime read may carry stays in the one table"
    )]
    async fn runtime_changed(&mut self, changed: &events::RuntimeChanged) -> Result<(), MayError> {
        let mut live = std::collections::HashSet::new();
        if let Some(wait) = &changed.runtime.waiting_permission
            && !self.seen_interactions.contains_key(&wait.id)
        {
            self.open_wait(
                &wait.id,
                "permission",
                format!("permission:{}", wait.mode),
                serde_json::to_value(wait).map_err(|_| {
                    MayError::Protocol("May permission details could not be encoded".to_owned())
                })?,
            )
            .await;
        }
        if let Some(wait) = &changed.runtime.waiting_workspace
            && !self.seen_interactions.contains_key(&wait.id)
        {
            self.open_wait(
                &wait.id,
                "workspace",
                "workspace".to_owned(),
                serde_json::json!({
                    "path": wait.path,
                    "reason": wait.reason,
                }),
            )
            .await;
        }
        live.extend(
            changed
                .runtime
                .waiting_permission
                .iter()
                .map(|w| w.id.clone()),
        );
        live.extend(
            changed
                .runtime
                .waiting_workspace
                .iter()
                .map(|w| w.id.clone()),
        );
        // Resolved waits free their approvals — a late decision answers
        // "no longer waiting" rather than reviving a stale request.
        self.approvals
            .retain(|_, wait| live.contains(&wait.interaction_id));
        self.seen_interactions.retain(|id, _| live.contains(id));

        // The question surface — blocking waits and open sets — is state
        // like modes: a count-only `MayQuestionsChanged` when its
        // signature moves, never a prompt in the transcript. The same
        // dedup the GET and the submit share decides both.
        let waits: Vec<_> = work::waits(&changed.runtime).collect();
        let pending = waits.len();
        let sig = serde_json::to_string(&waits).unwrap_or_default();
        if self.questions_sig.as_deref() != Some(sig.as_str()) {
            let was = self.questions_sig.replace(sig);
            if pending > 0 || was.is_some() {
                emit(
                    &self.outputs,
                    SessionOutput::Event {
                        event: HarnessEvent::MayQuestionsChanged {
                            pending: u32::try_from(pending).unwrap_or(u32::MAX),
                        },
                    },
                )
                .await;
            }
        }

        // The pending-message queue is state too — the visible entries
        // signed, a move invalidates the clients' queue panels. And a
        // turn ending — idle from anything — is when the stored
        // conversation grew: one `History` invalidation, never per
        // chunk.
        let queue_sig = serde_json::to_string(
            &turns::queue_entries(&changed.runtime)
                .iter()
                .map(|entry| {
                    serde_json::json!([
                        entry.id,
                        entry.state,
                        entry.content,
                        entry.delivery_mode,
                        entry.created_at,
                        entry
                            .attachments
                            .iter()
                            .map(|a| &a.name)
                            .collect::<Vec<_>>(),
                    ])
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        // Like the questions surface: the first snapshot is the
        // baseline — an empty queue on open invalidates nothing; a
        // move under a prior baseline does.
        if self.queue_sig.as_deref() != Some(queue_sig.as_str()) {
            let was = self.queue_sig.replace(queue_sig);
            if was.is_some() || !turns::queue_entries(&changed.runtime).is_empty() {
                self.work_dirty |= events::sections::QUEUE;
                self.work_dirty_at
                    .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
            }
        }
        // A turn ending is non-idle → idle — the baseline's idle on
        // open is not a completion.
        if changed.runtime.state == "idle"
            && self
                .last_runtime_state
                .as_deref()
                .is_some_and(|state| state != "idle")
        {
            self.work_dirty |= events::sections::HISTORY;
            self.work_dirty_at
                .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
        }
        self.last_runtime_state = Some(changed.runtime.state.clone());

        // Modes are state, not conversation: a changed snapshot is one
        // `MayModes` event, and a checkpoint owes the next dump the new
        // record — including a change made while the session idles.
        let modes = changed.runtime.modes();
        if self.last_modes.as_ref() != Some(&modes) {
            self.last_modes = Some(modes.clone());
            emit(
                &self.outputs,
                SessionOutput::Event {
                    event: HarnessEvent::MayModes { state: modes },
                },
            )
            .await;
            self.checkpoint_dirty = true;
        }
        Ok(())
    }

    /// `PATCH` the session's model + effort, then read the session back:
    /// the model in effect must be the one asked for, or the patch
    /// silently did nothing and the caller hears it.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "&self is not Send-safe here — the driver is not Sync — so the command handler's &mut self receiver is the call shape"
    )]
    async fn set_model(&mut self, choice: &ModelChoice) -> Result<(), MayError> {
        // The bound catalog is the authority — a model outside it, or an
        // effort the model does not accept, is refused before the wire.
        let offered = self
            .models
            .iter()
            .find(|option| option.id == choice.model)
            .ok_or_else(|| {
                MayError::Protocol(format!(
                    "the model `{}` is not one this session may run",
                    choice.model
                ))
            })?;
        if let Some(effort) = &choice.effort
            && !offered.efforts.iter().any(|level| level == effort)
        {
            return Err(MayError::Protocol(format!(
                "`{effort}` is not an effort `{}` accepts",
                offered.id
            )));
        }
        let qualified = format!("flyco::{}", choice.model);
        // May answers the PATCH with the patched session — the response
        // is the readback, checked on model *and* effort: a stale
        // override (`null` asked, kept anyway) fails here, not later.
        let patched = self
            .client
            .patch_session(
                &self.session,
                &client::SessionPatch {
                    model: Some(qualified.clone()),
                    // Tri-state: `null` clears a previous effort.
                    reasoning_effort: Some(choice.effort.clone()),
                    ..client::SessionPatch::default()
                },
            )
            .await?;
        if patched.model != qualified || patched.reasoning_effort != choice.effort {
            return Err(MayError::Protocol(format!(
                "the session runs `{}` at `{:?}`, not the selected `{qualified}` at `{:?}`",
                patched.model, patched.reasoning_effort, choice.effort
            )));
        }
        Ok(())
    }

    /// A fresh permission or workspace wait becomes one
    /// [`SessionOutput::ApprovalRequest`] — the daemon's interaction id
    /// remembered under our approval id so the answer routes back.
    async fn open_wait(
        &mut self,
        wait_id: &str,
        kind: &'static str,
        tool: String,
        input: serde_json::Value,
    ) {
        let approval = ApprovalId::generate();
        self.seen_interactions.insert(wait_id.to_owned(), approval);
        self.approvals.insert(
            approval,
            PendingWait {
                interaction_id: wait_id.to_owned(),
                kind,
            },
        );
        emit(
            &self.outputs,
            SessionOutput::ApprovalRequest {
                id: approval,
                tool,
                input,
                suggestions: None,
            },
        )
        .await;
    }

    /// One translated harness event — turn tracking first, the emit,
    /// then the ending's checkpoint and history invalidation.
    async fn harness_event(&mut self, event: HarnessEvent) -> Result<(), MayError> {
        // A delta, tool or terminal frame naming a turn that never
        // opened on this stream is the lost stretch's leftover —
        // while a gap is pending, and while the resolved gap still
        // awaits the next real turn (May publishes `idle` before the
        // pre-gap turn's `done`/`end`). Suppress it, never synthesize
        // its ending. The turn open when the gap started still settles
        // by its own frames, and a `TurnStarted` opens a real new turn.
        if (self.gap_snapshot.is_some() || self.awaiting_start_after_gap)
            && let Some(turn_id) = continuing_turn_id(&event)
            && self.active_turn.as_deref() != Some(turn_id)
        {
            return Ok(());
        }
        let completed = matches!(
            &event,
            HarnessEvent::TurnCompleted { .. } | HarnessEvent::TurnFailed { .. }
        );
        match &event {
            HarnessEvent::TurnStarted { turn_id } => {
                self.running = true;
                self.active_turn = Some(turn_id.clone());
                self.turn_stats = events::TurnStats::default();
                // A real new turn ends the post-gap suppression.
                self.awaiting_start_after_gap = false;
            }
            HarnessEvent::TurnCompleted { .. } | HarnessEvent::TurnFailed { .. } => {
                self.running = false;
                self.active_turn = None;
                self.turn_stats = events::TurnStats::default();
            }
            _ => {}
        }
        emit(&self.outputs, SessionOutput::Event { event }).await;
        // The checkpoint follows the turn's real ending, not the
        // flush — a machine reclaimed mid-idle otherwise carries
        // nothing. The conversation grew too: done or failed,
        // history owes a refresh.
        if completed {
            self.work_dirty |= events::sections::HISTORY;
            self.work_dirty_at
                .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
            self.checkpoint_dirty = true;
            self.checkpoint_if_dirty().await?;
        }
        Ok(())
    }

    /// One SSE frame's dispatch.
    async fn frame(&mut self, event: client::Event) -> Result<(), MayError> {
        match events::translate(&self.session, &event)? {
            Frame::Event(event) => {
                self.harness_event(event).await?;
            }
            Frame::Runtime(changed) => {
                self.running = changed.runtime.state == "running";
                if self.gap_snapshot.is_some() && changed.runtime.state == "idle" {
                    // A buffered idle may predate the latest busy
                    // snapshot — only a fresh read decides the gap.
                    self.recover_gap().await?;
                } else {
                    self.runtime_changed(&changed).await?;
                }
            }
            Frame::Notice(message) => {
                emit(
                    &self.outputs,
                    SessionOutput::Event {
                        event: HarnessEvent::LocalCommandOutput { content: message },
                    },
                )
                .await;
            }
            Frame::Compacted => {
                // `session_compaction` `applied` — the POST's 200 was
                // never the success, this frame is.
                emit(
                    &self.outputs,
                    SessionOutput::Event {
                        event: HarnessEvent::ContextCompacted,
                    },
                )
                .await;
                self.checkpoint_dirty = true;
                self.checkpoint_if_dirty().await?;
            }
            Frame::End { turn_id, outcome } => {
                // A turn's close can move PRs and the board — and it
                // grew the stored conversation. Back-to-back queued
                // turns may never show idle, so the frame itself
                // invalidates history.
                self.work_dirty |= events::sections::REPOSITORIES
                    | events::sections::SWARM
                    | events::sections::HISTORY;
                self.work_dirty_at
                    .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
                // `end` is the daemon's own close — a turn that already
                // produced `done`/`error`/`paused` has its ending, and
                // only one still open owes the transcript its terminal.
                // A queued follow-up runs without `done`: `completed`
                // lands it a TurnCompleted carrying the usage the
                // session_agent frames collected for it.
                if self.active_turn.as_deref() == Some(turn_id.as_str()) {
                    self.active_turn = None;
                    self.running = false;
                    let event = if outcome == "completed" {
                        HarnessEvent::TurnCompleted {
                            turn_id,
                            usage: std::mem::take(&mut self.turn_stats).into(),
                        }
                    } else {
                        self.turn_stats = events::TurnStats::default();
                        HarnessEvent::TurnFailed {
                            turn_id,
                            error: format!("the turn ended {outcome}"),
                        }
                    };
                    emit(&self.outputs, SessionOutput::Event { event }).await;
                    self.checkpoint_dirty = true;
                    self.checkpoint_if_dirty().await?;
                }
                if self.gap_snapshot.is_some() {
                    // A turn's close is when the session may have
                    // idled — only a fresh read decides the gap.
                    self.recover_gap().await?;
                }
            }
            Frame::Reset { id } => {
                // `events` only lets an `epoch.index`-indexed reset
                // reach here — `apply_reset` does the resync, deduped
                // on its id; a real reset supersedes a pending gap.
                self.apply_reset(Some(&id)).await?;
            }
            Frame::ReplayGap => {
                // May's resubscribe preface — the frames between the
                // last cursor and now are gone; the stream itself is
                // sound. No reconnect (its `ownsTurn` would kill the
                // session's work), no draft or handle loss.
                self.cursor = None;
                self.gap_through = None;
                self.recover_gap().await?;
            }
            // Usage belongs to the turn it names — a report for the
            // turn that is not open (a stale frame, another run's
            // leftovers) changes nothing.
            Frame::RequestUsage { turn_id, stats } => {
                if self.active_turn.as_deref() == Some(turn_id.as_str()) {
                    self.turn_stats.prompt_tokens = stats.prompt_tokens;
                    self.turn_stats.completion_tokens = stats.completion_tokens;
                }
            }
            Frame::ContextWindow { turn_id, tokens } => {
                if self.active_turn.as_deref() == Some(turn_id.as_str()) {
                    self.turn_stats.context_window = Some(tokens);
                }
            }
            Frame::Work(event) => self.mark_work(&event),
            Frame::Ignored => {}
        }
        Ok(())
    }

    /// `MayAction::Rewind` — validation runs entirely on this task:
    /// the revision is re-read fresh, the target row must be a real
    /// user prompt, the handles are minted and budget-checked BEFORE
    /// anything mutates, then the native POST, then the reset that
    /// confirms it on this same stream.
    async fn rewind(
        &mut self,
        entry_id: &str,
        revision: &str,
        instance: &str,
    ) -> Result<MayReply, MayError> {
        // Only an idle session rewinds — a running turn never loses its
        // ground under it, and a latched cooldown already has requests
        // refused.
        if self.running
            || self
                .control_wait
                .is_some_and(|at| tokio::time::Instant::now() < at)
        {
            return Ok(MayReply::refused(
                "the session is busy — wait for it to settle",
            ));
        }
        // A canonical positive decimal — no sign, padding or spaces.
        let requested = entry_id
            .parse::<i64>()
            .ok()
            .filter(|row| *row > 0 && row.to_string() == entry_id)
            .ok_or_else(|| {
                MayError::Protocol("the rewind target is not a history entry".to_owned())
            })?;
        let state = checkpoint::history_state(
            &self.home,
            &self.session,
            Some(requested),
            self.agent.as_ref(),
        )
        .await?;
        if state.revision(instance, &self.session) != revision {
            return Ok(MayReply::refused(
                "the history changed — refresh before rewinding",
            ));
        }
        let Some(target) = state.target else {
            return Ok(MayReply::refused(
                "that prompt is not in the history anymore",
            ));
        };
        let expected = target.prompts;
        let records = target.attachments;
        // The private handles are minted and checked BEFORE the POST —
        // a record the daemon cannot reuse refuses the whole action
        // without one row removed.
        let handles = self.mint_handles(&records)?;
        let reply = MayReply::Rewound {
            entry_id: entry_id.to_owned(),
            attachments: handles
                .iter()
                .map(|handle| MayRestoredAttachment {
                    name: handle.name.clone(),
                    target: handle.target.clone(),
                })
                .collect(),
        };
        // The reply travels the typed channel — it must fit.
        let encoded =
            serde_json::to_vec(&reply).map_err(|source| MayError::Internal(source.to_string()))?;
        if encoded.len() > flyco_core::may::MAY_REPLY_BYTES_MAX {
            return Err(MayError::Protocol(
                "the rewind's answer passes the reply ceiling".to_owned(),
            ));
        }
        let cut = self.client.rewind(&self.session, entry_id).await?;
        // The first removed row may sit above the asked prompt when
        // hidden context precedes it — never below.
        if !(0 < cut && cut <= requested) {
            return Err(MayError::Protocol(format!(
                "the rewind answered a cut beyond its target ({cut})"
            )));
        }
        // Committed — May publishes the reset on this same stream before
        // the 200 returns anywhere else; an intervening frame takes the
        // ordinary path, no second socket ever opens. Whether the
        // signal arrives or the wait fails, the reconcile runs against
        // the session's real state first — the marker, the fresh
        // counts, the checkpoint — then the original error surfaces.
        let arrived = self.await_reset().await;
        let applied = self
            .apply_reset(arrived.as_ref().ok().map(String::as_str))
            .await?;
        arrived?;
        let Some(retained) = applied else {
            // Already applied by a racing reset of the same id.
            return Err(MayError::Protocol(
                "the rewind's reset was already applied".to_owned(),
            ));
        };
        if retained != expected {
            // The count the native helper predicted for this cut is the
            // only honest outcome — anything else is a foreign state.
            return Err(MayError::Protocol(
                "the rewind left a different timeline than asked".to_owned(),
            ));
        }
        // `send_replace` stores even with no receiver — the handles
        // survive until the next send spends them.
        let _ = self.restored.send_replace(handles);
        Ok(reply)
    }

    /// The attachment records a rewound prompt held → private handles —
    /// minted and checked BEFORE anything mutates; a record the daemon
    /// cannot reuse refuses the whole action without one row removed.
    fn mint_handles(
        &self,
        records: &[checkpoint::RestoredRecord],
    ) -> Result<Vec<turns::RestoreHandle>, MayError> {
        let mut handles = Vec::with_capacity(records.len());
        let mut meta_total = 0usize;
        for record in records {
            if record.url.is_empty() {
                // An inline mention is `text`, url-less and carrying its
                // content — anything else is a stored upload.
                if record.kind != "text" || record.text_content.is_none() {
                    return Err(MayError::Protocol(
                        "a restored attachment is not a stored upload".to_owned(),
                    ));
                }
            } else {
                turns::check_upload_url(&self.session, &record.url, &record.name, &record.id)?;
            }
            meta_total += record.name.len()
                + record.url.len()
                + record.text_content.as_deref().map_or(0, str::len);
            if meta_total > turns::MAX_UPLOAD_BYTES {
                return Err(MayError::Protocol(
                    "the rewind's attachments pass the message ceiling".to_owned(),
                ));
            }
            handles.push(turns::RestoreHandle {
                target: uuid::Uuid::new_v4().to_string(),
                id: record.id.clone(),
                name: record.name.clone(),
                kind: record.kind.clone(),
                url: record.url.clone(),
                text_content: record.text_content.clone(),
            });
        }
        Ok(handles)
    }

    /// The reset a committed rewind publishes — read off this same
    /// stream within [`client::REQUEST_BUDGET`]; intervening frames
    /// take the ordinary path, no second socket ever opens. A timeout,
    /// a dead stream or a stream error is an error — the caller
    /// reconciles against the session's real state before surfacing it.
    async fn await_reset(&mut self) -> Result<String, MayError> {
        let deadline = tokio::time::Instant::now() + client::REQUEST_BUDGET;
        loop {
            let frame = tokio::time::timeout_at(deadline, self.stream.next())
                .await
                .map_err(|_| MayError::TimedOut {
                    context: "the rewind's reset",
                })?;
            match frame {
                Some(Ok(event)) => {
                    if !self.accept_cursor(&event) {
                        continue;
                    }
                    let translated = events::translate(&self.session, &event)?;
                    match translated {
                        Frame::Reset { id } => return Ok(id),
                        // A gap mid-await is no confirmation — the
                        // caller's reconcile still runs, the error is
                        // what surfaces.
                        Frame::ReplayGap => {
                            return Err(MayError::Protocol(
                                "the session's event stream reported a replay gap".to_owned(),
                            ));
                        }
                        _ => self.frame(event).await?,
                    }
                }
                Some(Err(error)) => {
                    return Err(MayError::Stream(format!(
                        "the event stream broke before the reset: {error}"
                    )));
                }
                None => {
                    return Err(MayError::Stream(
                        "the event stream ended before the reset".to_owned(),
                    ));
                }
            }
        }
    }

    /// An indexed reset — May's own rewind, or the one this driver just
    /// posted — landed: everything the old timeline held is cleared,
    /// the authoritative runtime is re-read and `MayRewound` emits once
    /// per reset id with the prompts the post state retains.
    ///
    /// # Errors
    ///
    /// Returns [`MayError`] when the post-state read fails.
    async fn apply_reset(&mut self, reset_id: Option<&str>) -> Result<Option<u64>, MayError> {
        if let Some(id) = reset_id
            && self.last_reset.as_deref() == Some(id)
        {
            return Ok(None);
        }
        // A real indexed reset supersedes a pending gap entirely —
        // pending, watermark and the post-gap suppression alike.
        self.gap_snapshot = None;
        self.gap_through = None;
        self.awaiting_start_after_gap = false;
        // Everything the old timeline held is gone — an in-flight turn,
        // its stats, the running mark, every approval mapping and the
        // handles minted under it.
        self.active_turn = None;
        self.turn_stats = events::TurnStats::default();
        self.running = false;
        self.approvals.clear();
        self.seen_interactions.clear();
        self.restored.send_replace(Vec::new());
        // Every panel's rows came from the old timeline — one All
        // invalidation, the checkpoint flush even when the dump is
        // empty — marked before any fallible read so an early error
        // still leaves the session dirty.
        self.work_dirty |= events::sections::ALL;
        self.work_dirty_at
            .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
        self.checkpoint_dirty = true;
        // An empty signature forces `runtime_changed` to publish the
        // fresh question count even when it equals the old — the reset
        // already changed what that count means.
        self.questions_sig = Some(String::new());
        // The two post-state reads are independent — the runtime the
        // session runs under and the count the marker carries.
        let (runtime, state) = tokio::try_join!(
            self.client.runtime(&self.session),
            checkpoint::history_state(&self.home, &self.session, None, self.agent.as_ref()),
        )?;
        // The marker lands BEFORE the runtime's own events — a client
        // drops its pending view first, then the fresh counts land.
        emit(
            &self.outputs,
            SessionOutput::Event {
                event: HarnessEvent::MayRewound {
                    retained_prompts: state.prompts,
                },
            },
        )
        .await;
        // The post runtime may already be busy — a turn the cut left
        // running keeps the busy refusal; idle from `apply_reset`'s
        // clear becomes whatever the runtime really reports.
        self.running = runtime.state == "running";
        let changed = events::RuntimeChanged {
            session_id: self.session.clone(),
            runtime,
        };
        self.runtime_changed(&changed).await?;
        self.checkpoint_if_dirty().await?;
        // The applied id lands only after the state it produced — a
        // failed read never marks a reset seen.
        if let Some(id) = reset_id {
            self.last_reset = Some(id.to_owned());
        }
        Ok(Some(state.prompts))
    }

    /// Whether this frame is new enough to process — `false` drops a
    /// stale re-delivery. Also owns the resume cursor: an id-less or
    /// malformed `id:` never becomes the resume point, and a `reset`
    /// frame is never dropped (a foreign one is the wire fault
    /// `translate` names, a cursorless one re-opens the gap barrier,
    /// an indexed one is the real rewind).
    fn accept_cursor(&mut self, event: &client::Event) -> bool {
        if let Some((epoch, index)) = events::cursor_parts(&event.id, false) {
            // The gap watermark: same-epoch re-deliveries at or below
            // it are the missing stretch already captured; anything
            // beyond — or another epoch's — clears the barrier.
            if event.kind != "reset"
                && let Some((through_epoch, through_index)) = self.gap_through
            {
                if epoch == through_epoch && index <= through_index {
                    return false;
                }
                self.gap_through = None;
            }
            self.cursor = Some(event.id.clone());
        }
        true
    }
    /// The cursorless reset a resubscribe opens with — May lost the
    /// frames between our last cursor and now. One `get_session` per
    /// (re)check restores committed history on this same channel; the
    /// snapshot's cursor is the watermark restored rows may not pass,
    /// planted — and the resume cursor floored — on busy reads too, so
    /// a disconnect before the next live frame never reopens with
    /// `None`. A busy session keeps the gap pending and waits on this
    /// stream — real waits and turns still process.
    async fn recover_gap(&mut self) -> Result<(), MayError> {
        let session = self
            .client
            .get_session(&self.session)
            .await?
            .ok_or_else(|| MayError::Protocol("the session is gone from its daemon".to_owned()))?;
        let Some(runtime) = session.runtime else {
            return Err(MayError::Protocol(
                "the session snapshot carried no runtime".to_owned(),
            ));
        };
        let through = events::cursor_parts(
            session.cursor.as_deref().ok_or_else(|| {
                MayError::Protocol("the session snapshot carried no cursor".to_owned())
            })?,
            true,
        )
        .ok_or_else(|| {
            MayError::Protocol("the session snapshot's cursor was malformed".to_owned())
        })?;
        // Inside one epoch the watermark only moves forward — a later
        // snapshot's higher index subsumes the earlier capture; a new
        // epoch replaces it outright.
        let through = match self.gap_snapshot {
            Some((epoch, index)) if epoch == through.0 => (epoch, index.max(through.1)),
            _ => through,
        };
        self.gap_snapshot = Some(through);
        self.gap_through = Some(through);
        // The resume point is the snapshot's watermark — a live frame
        // already ahead of it in the same epoch is never rewound; a
        // different epoch's cursor supersedes entirely.
        let ahead = self
            .cursor
            .as_deref()
            .and_then(|id| events::cursor_parts(id, false))
            .is_some_and(|(epoch, index)| epoch == through.0 && index > through.1);
        if !ahead {
            self.cursor = Some(format!("{}.{}", through.0, through.1));
        }
        if runtime.state == "idle" {
            self.finish_gap(runtime).await
        } else {
            // Busy — the committed timeline restores only once it
            // settles; the snapshot's own waits still surface.
            self.running = true;
            let changed = events::RuntimeChanged {
                session_id: self.session.clone(),
                runtime,
            };
            self.runtime_changed(&changed).await
        }
    }

    /// The gap's idle resolution — committed history replaces what the
    /// transcript showed: in-flight tracking clears (handles and real
    /// approvals keep), orphan turn frames stay suppressed until the
    /// next real `TurnStarted` (May publishes `idle` before the
    /// pre-gap turn's `done`/`end`), and `MayHistorySynced` emits
    /// BEFORE the authoritative runtime's own questions and waits —
    /// clients drop the prior conversation first, then the fresh
    /// counts land.
    async fn finish_gap(&mut self, runtime: events::RuntimeSnapshot) -> Result<(), MayError> {
        if self.gap_snapshot.take().is_none() {
            return Err(MayError::Internal(
                "a replay gap resolved without its snapshot".to_owned(),
            ));
        }
        // The committed count reads only now that the session idles —
        // a mid-run count would name a still-moving timeline.
        let state =
            checkpoint::history_state(&self.home, &self.session, None, self.agent.as_ref()).await?;
        self.running = false;
        self.active_turn = None;
        self.turn_stats = events::TurnStats::default();
        self.awaiting_start_after_gap = true;
        // Every panel's rows came from frames the stream may have
        // skipped — one All invalidation, coalesced with whatever the
        // gap period already dirtied.
        self.work_dirty |= events::sections::ALL;
        self.work_dirty_at
            .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
        self.checkpoint_dirty = true;
        // An empty signature forces the real question count out even
        // when it equals the last one — the sync changed what it means.
        self.questions_sig = Some(String::new());
        emit(
            &self.outputs,
            SessionOutput::Event {
                event: HarnessEvent::MayHistorySynced {
                    retained_prompts: state.prompts,
                },
            },
        )
        .await;
        let changed = events::RuntimeChanged {
            session_id: self.session.clone(),
            runtime,
        };
        self.runtime_changed(&changed).await?;
        self.checkpoint_if_dirty().await?;
        Ok(())
    }

    /// The stream died or ended — reopen at the last cursor, a bounded
    /// full-jitter climb. A stream that died before it held for
    /// [`STREAM_STABLE`] keeps climbing; only a held one resets the
    /// ladder — an instant-EOF loop must not stay at its floor.
    async fn reconnect(&mut self) -> bool {
        if let Some(opened) = self.stream_opened.take()
            && opened.elapsed() >= STREAM_STABLE
        {
            self.reconnect_attempt = 0;
        }
        loop {
            if self.reconnect_attempt >= RECONNECT_ATTEMPTS {
                return false;
            }
            self.reconnect_attempt += 1;
            let cap = 50u64
                .saturating_mul(1u64 << self.reconnect_attempt.min(5))
                .min(2_000);
            tokio::time::sleep(Duration::from_millis(rand::random_range(0..=cap))).await;
            if let Ok(stream) = self
                .client
                .events(&self.session, self.cursor.as_deref())
                .await
            {
                self.stream = Box::pin(stream);
                self.stream_opened = Some(tokio::time::Instant::now());
                // A gap in frames is invisible here — every work panel
                // is potentially stale. Through the shared debounce: a
                // live resubscribe whose first frame is the gap reset
                // coalesces into the recovery's own All, never twice.
                self.work_dirty |= events::sections::ALL;
                self.work_dirty_at
                    .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
                return true;
            }
        }
    }

    /// A work frame's sections go dirty unless its row's marker repeats
    /// what the stream already showed — `work_marks` holds each deduped
    /// row's last marker, a removal clears it.
    fn mark_work(&mut self, event: &events::WorkEvent) {
        if let Some(key) = &event.key {
            match &event.marker {
                Some(marker) => {
                    if self.work_marks.get(key) == Some(marker) {
                        // The same upsert again — a stream re-publication,
                        // not a change.
                        return;
                    }
                    self.work_marks.insert(key.clone(), marker.clone());
                }
                None => {
                    self.work_marks.remove(key);
                }
            }
        }
        self.work_dirty |= event.bits;
        // The first mark starts the window — sustained changes flush at
        // its deadline, not never, because `get_or_insert` never moves it.
        self.work_dirty_at
            .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
    }

    /// The coalesced invalidation — one `MayWorkChanged` per burst, the
    /// single section that moved or `All` when several did.
    async fn flush_work_dirty(&mut self) {
        let bits = std::mem::take(&mut self.work_dirty);
        self.work_dirty_at = None;
        if bits == 0 {
            return;
        }
        emit(
            &self.outputs,
            SessionOutput::Event {
                event: HarnessEvent::MayWorkChanged {
                    section: events::work_section(bits),
                },
            },
        )
        .await;
    }

    /// Kicks one swarm subscribe beside the loop — a spawned future
    /// polled in the select, so a slow or hanging `/api/events` open
    /// never stalls the session's own stream. Each kick counts an
    /// attempt; only a stream that held `STREAM_STABLE` resets them.
    /// Best effort: a daemon without swarm answers `404` and the
    /// session runs without board invalidations.
    fn swarm_subscribe(&mut self) {
        if self.swarm_stream.is_some() || self.swarm_pending.is_some() {
            return;
        }
        if self.swarm_attempt >= SWARM_RECONNECT_ATTEMPTS {
            return;
        }
        self.swarm_attempt += 1;
        let client = self.client.clone();
        self.swarm_pending = Some(tokio::spawn(async move { client.swarm_events().await }));
    }

    /// The stream opened — `opened_at` stamps it, and nothing else: an
    /// attempt was already counted at the kick, and the ladder resets
    /// only when the stream has HELD `STREAM_STABLE` when it ends.
    fn swarm_opened(&mut self, stream: client::EventStream) {
        self.swarm_stream = Some(stream);
        self.swarm_opened_at = Some(tokio::time::Instant::now());
    }

    /// The stream ended: the attempt was already counted at the kick —
    /// an early end only climbs by staying on the ladder; an end after
    /// `STREAM_STABLE` resets it. The board's signature stays: a
    /// resubscribed frame that no longer names it is the disappearance,
    /// and must invalidate too.
    fn swarm_ended(&mut self) {
        self.swarm_stream = None;
        if self
            .swarm_opened_at
            .take()
            .is_some_and(|at| at.elapsed() >= STREAM_STABLE)
        {
            self.swarm_attempt = 0;
        }
        self.swarm_retry();
    }

    /// The swarm stream's own bounded ladder — full jitter, capped, and
    /// terminal: after [`SWARM_RECONNECT_ATTEMPTS`] the board stays
    /// refresh-on-demand rather than polling.
    fn swarm_retry(&mut self) {
        if self.swarm_attempt >= SWARM_RECONNECT_ATTEMPTS {
            return;
        }
        let cap = 200u64
            .saturating_mul(1u64 << self.swarm_attempt.min(5))
            .min(30_000);
        self.swarm_retry_at =
            Some(tokio::time::Instant::now() + Duration::from_millis(rand::random_range(0..=cap)));
    }

    /// One `swarm` frame: `{"host_machine","boards":[…]}` — the board
    /// this session is a member of decided by the member rows, never by
    /// a name a client supplies. Any change to that board — including
    /// its disappearance — dirties the Swarm section; foreign boards
    /// pass silently. A `sleep` frame carries the daemon-wide state —
    /// the signature speaks `(asleep, here, reminders)`, never the raw
    /// origin, and any change dirties Profiles like a reconnect does.
    fn swarm_frame(&mut self, event: &client::Event) {
        if event.kind == "sleep" {
            #[derive(serde::Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct SleepFrame {
                asleep: bool,
                #[serde(default)]
                origin: Option<String>,
                #[serde(default)]
                reminders: u64,
            }
            let payload: SleepFrame = match serde_json::from_str(&event.data) {
                Ok(payload) => payload,
                Err(_) => return,
            };
            let signature = (
                payload.asleep,
                payload.origin.as_deref() == Some(self.session.as_str()),
                payload.reminders,
            );
            if Some(signature) != self.sleep_sig {
                self.sleep_sig = Some(signature);
                self.work_dirty |= events::sections::PROFILES;
                self.work_dirty_at
                    .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
            }
            return;
        }
        if matches!(
            event.kind.as_str(),
            "bot_state" | "bot_chat" | "bot_trace" | "bot_approval" | "bot_memory"
        ) {
            // Bot frames are opaque here — the digest of kind + data
            // is the dedupe marker; nothing raw is kept or forwarded.
            let signature = work::identity_of(&serde_json::json!([event.kind, event.data]));
            if self.bots_sig.as_ref() != Some(&signature) {
                self.bots_sig = Some(signature);
                self.work_dirty |= events::sections::BOTS;
                self.work_dirty_at
                    .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
            }
            return;
        }
        if event.kind != "swarm" {
            return;
        }
        let payload: work::SwarmBoardsFrame = match serde_json::from_str(&event.data) {
            Ok(payload) => payload,
            Err(_) => return,
        };
        // The board ours: hosted by the answering machine, with a member
        // on it that is this session. The board itself — epoch, max seq,
        // every member's name, address, activity and roots — is what a
        // change is seen by: a membership or activity shift invalidates,
        // a replayed frame does not, the board vanishing invalidates.
        let ours = payload.boards.iter().find(|board| {
            board.host_machine == payload.host_machine
                && board.members.iter().any(|member| {
                    member.machine == payload.host_machine && member.session_id == self.session
                })
        });
        if ours.cloned() != self.swarm_sig {
            self.swarm_sig = ours.cloned();
            self.work_dirty |= events::sections::SWARM;
            self.work_dirty_at
                .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
        }
    }

    /// Reads the local checkpoint and uploads it when it moved — the
    /// sha2 digest is the comparison, so entries appended after a mark
    /// count as change too. A `429`'s `Retry-After` is latched: until it
    /// elapses the next snapshot surfaces the exhaustion instead of
    /// spending the request.
    async fn snapshot_checkpoint(&mut self) -> Result<(), MayError> {
        let Some(mut dump) =
            checkpoint::read(&self.home, &self.session, self.agent.as_ref()).await?
        else {
            return Ok(());
        };
        // The modes ride the dump as one more record, so the session a
        // restore builds elsewhere is configured the same — a change
        // with no transcript entries changes the digest and uploads.
        if let Some(modes) = &self.last_modes {
            checkpoint::append_modes(&mut dump.jsonl, modes);
        }
        // The task list rides the dump too — read live at snapshot time
        // (never the cached view) so an edit with no transcript entries
        // still migrates.
        let tasks = self.client.tasks(&self.session).await?;
        checkpoint::append_tasks(&mut dump.jsonl, &tasks.content);
        let digest = checkpoint::digest(&dump.jsonl);
        if self.checkpoint_digest == Some(digest) {
            self.checkpoint_dirty = false;
            return Ok(());
        }
        let Some(api) = &self.api else {
            self.checkpoint_digest = Some(digest);
            self.checkpoint_dirty = false;
            return Ok(());
        };
        if let Some(until) = self.control_wait {
            if until > tokio::time::Instant::now() {
                return Err(MayError::Control(ControlApiError::Transport(
                    "The control plane asked May to wait before saving another checkpoint."
                        .to_owned(),
                )));
            }
            self.control_wait = None;
        }
        // The batch cursor seeds from the stored count — a host picking
        // the session up mid-flight continues the number, never 0. A
        // refusal of the READ latches the same cooldown as a refused put.
        if self.checkpoint_seq.is_none() {
            let read = match api.get_transcript(checkpoint::stream()).await {
                Ok(read) => read,
                Err(error) => {
                    if let Some(wait) = error.retry_after() {
                        self.control_wait = Some(tokio::time::Instant::now() + wait);
                    }
                    return Err(MayError::Control(error));
                }
            };
            // Digests the stream's complete snapshots already carry —
            // the wire dedup's reference check, seeded off the same
            // read (no extra request). Only a clean fold earns the
            // batch position — a corrupt stored stream fails before it
            // is numbered from.
            self.checkpoint_files.seed(&read.body)?;
            self.checkpoint_seq = Some(read.batches);
        }
        let (compact, included) = self.checkpoint_files.prepare(&dump.jsonl)?;
        if let Some(seq) = self.checkpoint_seq.as_mut()
            && let Err(error) = checkpoint::upload(api, seq, &compact).await
        {
            // `seq` already moved past the puts that landed — whether
            // the refused one did too is unknowable, so the seeded
            // position is spent rather than reused.
            self.checkpoint_seq = None;
            if let Some(wait) = error.retry_after() {
                self.control_wait = Some(tokio::time::Instant::now() + wait);
            }
            return Err(MayError::Control(error));
        }
        // Bytes are durable only after every chunk landed — a refused
        // upload never marks a digest sent.
        self.checkpoint_files.confirm(included);
        self.checkpoint_digest = Some(digest);
        self.checkpoint_dirty = false;
        Ok(())
    }

    /// An archive flag change's flush: the History view shows the flag
    /// and the checkpoint dump carries it — one signal on the open
    /// connection, never a poll.
    async fn archive_changed(&mut self) -> Result<(), MayError> {
        self.checkpoint_dirty = true;
        self.work_dirty |= events::sections::HISTORY | events::sections::PROFILES;
        self.work_dirty_at
            .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
        self.checkpoint_if_dirty().await
    }

    /// A task-list save's flush: dirty the checkpoint so the restore
    /// carries the new file, invalidate the panels it changes, then
    /// run the snapshot — all inside the loop, never beside it.
    async fn tasks_saved(&mut self) -> Result<(), MayError> {
        self.checkpoint_dirty = true;
        self.work_dirty |= events::sections::TASKS | events::sections::REPOSITORIES;
        self.work_dirty_at
            .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
        self.checkpoint_if_dirty().await
    }

    /// A profiles write landed — dirty the section; the checkpoint is
    /// untouched: nothing here is transcript.
    fn profiles_changed(&mut self) {
        self.work_dirty |= events::sections::PROFILES;
        self.work_dirty_at
            .get_or_insert_with(|| tokio::time::Instant::now() + WORK_DEBOUNCE);
    }

    /// A completed turn or a finished compaction owes the checkpoint
    /// stream a fresh dump — taken lazily on flush/shutdown rather than
    /// per event, so a burst of frames is one read.
    async fn checkpoint_if_dirty(&mut self) -> Result<(), MayError> {
        if self.checkpoint_dirty {
            self.snapshot_checkpoint().await?;
        }
        Ok(())
    }

    /// `shutdown`: the checkpoint first — a machine dying before its
    /// dump leaves is a session that cannot resume — then the child.
    async fn shutdown(&mut self) -> Result<(), MayError> {
        self.checkpoint_if_dirty().await?;
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        Ok(())
    }
}

/// Writes `~/.may/config.toml` and `~/.may/mcp.json` under the agent's
/// home — every write by the agent's own uid through the helper, since
/// the home is the agent's tree and only its parent is managed.
async fn provision_home(
    home: &Path,
    mount: &Mount,
    gateway: &MayGateway,
    model: &str,
    agent: Option<&AgentUser>,
) -> Result<(), MayError> {
    tokio::fs::create_dir_all(home)
        .await
        .map_err(|source| MayError::Daemon {
            context: "the May home could not be created",
            source,
        })?;
    if let Some(user) = agent
        && user.needs_uid_switch()
    {
        // The home belongs to the agent; every file inside it is written
        // by the helper under that uid.
        chown_path(home, Some(user.uid), Some(user.gid)).map_err(|error| MayError::Daemon {
            context: "the May home could not be handed to the agent user",
            source: std::io::Error::other(error),
        })?;
    }

    let saved = settings::saved(home, agent).await?;
    let config = may_config_toml(&gateway.origin, &gateway.key, model, &saved)?;
    write_agent_file(
        &home.join(".may/config.toml"),
        config.as_bytes(),
        home,
        agent,
    )
    .await
    .map_err(|source| MayError::Daemon {
        context: "the May config could not be written",
        source,
    })?;
    write_agent_file(
        &home.join(".may/mcp.json"),
        mount.claude_managed_mcp().as_bytes(),
        home,
        agent,
    )
    .await
    .map_err(|source| MayError::Daemon {
        context: "the May MCP registry could not be written",
        source,
    })?;
    Ok(())
}

/// `~/.may/config.toml`, rendered typed — the gateway's loopback origin
/// and local key are the whole "credential" May ever sees.
fn may_config_toml(
    origin: &str,
    key: &str,
    model: &str,
    saved: &settings::SavedHome,
) -> Result<String, MayError> {
    #[derive(Serialize)]
    struct Browser {
        enabled: bool,
    }
    #[derive(Serialize)]
    struct Provider<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        api: &'a str,
        base_url: String,
        api_key: &'a str,
    }
    #[derive(Serialize)]
    struct Models<'a> {
        advanced: Vec<&'a str>,
        balanced: Vec<&'a str>,
        fast: Vec<&'a str>,
    }
    #[derive(Serialize)]
    struct Experimental {
        swarm: bool,
        swarm_mention_wake_limit: u32,
    }
    #[derive(Serialize)]
    struct Config<'a> {
        #[serde(flatten)]
        saved: &'a settings::SavedHome,
        browser: Browser,
        provider: BTreeMap<&'a str, Provider<'a>>,
        models: Models<'a>,
        experimental: Experimental,
    }

    let qualified = format!("flyco::{model}");
    let config = Config {
        saved,
        // No `[daemon]` listener at all: the daemon binds only its unix
        // socket until a tunnel's `PUT /api/daemon/local-listener` asks
        // for the real loopback bind — and the managed browser exists
        // only because the room's relay may drive it.
        browser: Browser { enabled: true },
        provider: BTreeMap::from([(
            "flyco",
            Provider {
                kind: "custom",
                api: "responses",
                base_url: format!("{origin}/v1"),
                api_key: key,
            },
        )]),
        models: Models {
            advanced: vec![qualified.as_str()],
            balanced: vec![qualified.as_str()],
            fast: vec![qualified.as_str()],
        },
        // Boards may exist for the session's worktree — flyco shows
        // them — but unattended @mention wakeups stay at zero: no turn
        // starts without the user, ever.
        experimental: Experimental {
            swarm: true,
            swarm_mention_wake_limit: 0,
        },
    };
    toml::to_string(&config)
        .map_err(|error| MayError::Internal(format!("the may config did not serialize: {error}")))
}

/// The `may daemon` child: agent-user, HOME under the managed tree,
/// stdio to nothing — its log is the socket's events, not our terminal.
/// `kill_on_drop` keeps the reaper honest on every return path.
fn spawn_daemon(
    home: &Path,
    program: Option<&Path>,
    agent: Option<&AgentUser>,
) -> Result<tokio::process::Child, MayError> {
    let mut command =
        tokio::process::Command::new(program.map_or_else(|| Path::new(MAY_BIN), Path::new));
    command.arg("daemon");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir(home);
    command.kill_on_drop(true);
    match agent {
        Some(user) => user.apply_tokio_command(
            &mut command,
            [
                ("HOME".to_owned(), home.to_string_lossy().into_owned()),
                ("PATH".to_owned(), "/usr/local/bin:/usr/bin:/bin".to_owned()),
            ],
        ),
        None => {
            command.env("HOME", home);
        }
    }
    command.spawn().map_err(|source| MayError::Daemon {
        context: "the session's `may daemon` could not be spawned",
        source,
    })
}

/// Bounded connect with full jitter — the socket binds on the daemon's
/// own clock, so startup retries rather than asserting once.
async fn wait_ready(client: &MayClient) -> Result<(), MayError> {
    let deadline = tokio::time::Instant::now() + STARTUP_BUDGET;
    let mut attempt = 0u32;
    loop {
        if matches!(
            tokio::time::timeout(Duration::from_secs(5), client.probe()).await,
            Ok(Ok(()))
        ) {
            return Ok(());
        }
        {
            if tokio::time::Instant::now() >= deadline {
                return Err(MayError::Daemon {
                    context: "the session's daemon never answered on its socket",
                    source: std::io::Error::from(std::io::ErrorKind::TimedOut),
                });
            }
            attempt += 1;
            let cap = 25u64.saturating_mul(1u64 << attempt.min(6)).min(1_000);
            tokio::time::sleep(Duration::from_millis(rand::random_range(0..=cap))).await;
        }
    }
}

/// The turn id a delta, tool or terminal frame belongs to — a
/// `TurnStarted` has one too but opens rather than continues, and is
/// never orphan-tested.
fn continuing_turn_id(event: &HarnessEvent) -> Option<&str> {
    match event {
        HarnessEvent::AssistantDelta { turn_id, .. }
        | HarnessEvent::ToolStarted { turn_id, .. }
        | HarnessEvent::ToolCompleted { turn_id, .. }
        | HarnessEvent::TurnCompleted { turn_id, .. }
        | HarnessEvent::TurnFailed { turn_id, .. } => Some(turn_id),
        _ => None,
    }
}

/// Resume-or-create: a same-machine resume reads the recorded id's
/// cursor; a new machine gets a fresh native session restored from the
/// checkpoint the control plane carries. Neither path throws an existing
/// conversation away.
/// The machine-local pieces a checkpoint restore needs — where
/// `history.db` lives, who runs the helper scripts, and the stream the
/// dump rides.
struct RestoreHome<'a> {
    /// The May data root the session provisions into.
    home: &'a Path,
    /// The session's agent user — the helper scripts' identity.
    agent: Option<&'a AgentUser>,
    /// The control plane the checkpoint stream speaks to.
    api: Option<&'a HttpControlApi>,
}

async fn open_session(
    client: &MayClient,
    request: &StartRequest,
    model: &str,
    effort: Option<&str>,
    models: &[ModelOption],
    restore: RestoreHome<'_>,
) -> Result<client::ApiSession, MayError> {
    let RestoreHome { home, agent, api } = restore;
    let qualified = format!("flyco::{model}");
    if let Some(recorded) = request.resume_session_id.as_deref() {
        if let Some(session) = client.get_session(recorded).await? {
            let session = reconcile_model(client, session, &qualified, effort).await?;
            return normalize_policy(client, session).await;
        }
        {
            // The id is unknown here — this is another machine. The
            // checkpoint the previous host flushed is the conversation;
            // without one there is nothing to continue and saying so
            // beats a silently blank session.
            let dump = match api {
                Some(api) => match checkpoint::download(api).await.map_err(MayError::Control)? {
                    Some((_, body)) => checkpoint::decode(&body)?,
                    None => None,
                },
                None => None,
            };
            let Some(dump) = dump else {
                return Err(MayError::Protocol(format!(
                    "session `{recorded}` is unknown on this machine and no checkpoint \
                     survives it — the conversation cannot be resumed here"
                )));
            };
            return restore_dump_session(
                client, request, models, home, agent, &qualified, effort, &dump,
            )
            .await;
        }
    }
    let id = client.create_session(&qualified, &request.workdir).await?;
    let session = client.get_session(&id).await?.ok_or_else(|| {
        MayError::Protocol("the created session could not be read back".to_owned())
    })?;
    let session = reconcile_model(client, session, &qualified, effort).await?;
    normalize_policy(client, session).await
}

/// The dump a machine change or a checkpoint-wins handoff restores —
/// modes, tasks and the archive flag all replay through the session's
/// own APIs under a fresh id.
#[expect(
    clippy::too_many_arguments,
    reason = "the restore shares the open's model, catalog and agent plumbing"
)]
async fn restore_dump_session(
    client: &MayClient,
    request: &StartRequest,
    models: &[ModelOption],
    home: &Path,
    agent: Option<&AgentUser>,
    qualified: &str,
    effort: Option<&str>,
    dump: &[u8],
) -> Result<client::ApiSession, MayError> {
    let fresh = client.create_session(qualified, &request.workdir).await?;
    // The flag rides the header — parsed before the restore so
    // a malformed dump never writes a row.
    let restore_archived = checkpoint::dump_archived(dump)?;
    checkpoint::restore(home, &fresh, dump, agent).await?;
    // The modes the dump carried are reapplied through the
    // session PATCH — model and effort stay the config's, which
    // is the account's authoritative selection, and a companion
    // outside the bound catalog is never sent. Unattended
    // approvals are flyco's policy, so `of_modes` never replays
    // a recorded `yolo`.
    // The modes PATCH's answer is the readback — checked
    // field-by-field; only a dump with no modes needs the GET.
    let session = if let Some(modes) = checkpoint::modes_record(dump)? {
        check_modes_companions(models, &modes)?;
        let patch = client::SessionPatch::of_modes(&modes);
        let actual = client.patch_session(&fresh, &patch).await?;
        check_patch_readback(&patch, &actual)?;
        actual
    } else {
        client.get_session(&fresh).await?.ok_or_else(|| {
            MayError::Protocol("the restored session vanished between create and read".to_owned())
        })?
    };
    // The task list the dump carried is rewritten through the
    // native PUT with the plan the restored session is actually
    // under — the file's text migrates, the plan stays the
    // runtime's.
    if let Some(content) = checkpoint::tasks_record(dump)? {
        let plan = session
            .runtime
            .as_ref()
            .map_or_default(|runtime| runtime.plan_state);
        let expected = work::SessionTasks {
            content,
            plan_state: plan,
        };
        let saved = client.put_tasks(&fresh, &expected).await?;
        if saved.plan_state != plan || saved.content != expected.content {
            return Err(MayError::Protocol(
                "the restored session did not echo the task list the PUT carried".to_owned(),
            ));
        }
    }
    let session = reconcile_model(client, session, qualified, effort).await?;
    let session = normalize_policy(client, session).await?;
    // The archive flag the dump carried rides the session's own
    // PATCH — last, after modes, tasks and policy settled; never
    // a row write. The PATCH's own session is the one returned —
    // its cursor is the stream's real resume point.
    if restore_archived {
        let patch = client::SessionPatch {
            archived: Some(true),
            // The restored session lifts out of any folder on archive.
            folder_id: Some(None),
            ..client::SessionPatch::default()
        };
        let session = client.patch_session(&fresh, &patch).await?;
        let state = checkpoint::history_state(home, &fresh, None, agent).await?;
        if !state.archived {
            return Err(MayError::Protocol(
                "the restored session's archive flag did not read back".to_owned(),
            ));
        }
        return Ok(session);
    }
    Ok(session)
}

/// What a handoff's open leaves for the driver — the stream position
/// its upload numbered from and the digests it sent.
struct ImportedHandoff {
    /// The session the import opened — always a fresh id.
    session: client::ApiSession,
    /// The checkpoint stream's batch count after the seeded upload.
    seq: u64,
    /// The digests the seeded upload confirmed durable.
    files: checkpoint::FileIndex,
}

/// The first line of an imported transcript — its source must be the
/// session the handoff declared.
#[derive(serde::Deserialize)]
struct ImportHeader<'a> {
    /// `checkpoint` or `history` — anything else is not a May dump.
    #[serde(rename = "type")]
    kind: &'a str,
    /// The session the dump was taken from.
    source_session: &'a str,
}

/// The type tag alone, for records after the header — a `message`
/// line's role rides the same parse.
#[derive(serde::Deserialize)]
struct ImportTag<'a> {
    /// The record's `type`.
    #[serde(rename = "type")]
    kind: &'a str,
    /// A `message` line's role; absent on every other record.
    role: Option<&'a str>,
}

/// The untrusted-upload gate — a handoff's transcript is validated
/// before it writes a row: a `checkpoint`/`history` header naming the
/// handoff's own source, then only `entry`, `message` and `flyco_file`
/// records (modes, tasks and private roles are the machine-change
/// stream's business, not an upload's), with at least one committed
/// user prompt. Nothing of the content is logged or echoed.
fn validate_import_dump(dump: &[u8], source: &str) -> Result<(), MayError> {
    let mut lines = dump
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty());
    let first = lines
        .next()
        .ok_or_else(|| MayError::Protocol("the handoff transcript is empty".to_owned()))?;
    let header: ImportHeader = serde_json::from_slice(first).map_err(|_| {
        MayError::Protocol("the handoff transcript's header did not parse".to_owned())
    })?;
    if !matches!(header.kind, "checkpoint" | "history") || header.source_session != source {
        return Err(MayError::Protocol(
            "the uploaded transcript does not name the handoff's session".to_owned(),
        ));
    }
    let mut prompts = 0u64;
    for line in lines {
        let tag: Option<ImportTag> = serde_json::from_slice(line).ok();
        let Some(tag) = tag else {
            return Err(MayError::Protocol(
                "a handoff transcript line did not parse".to_owned(),
            ));
        };
        match tag.kind {
            "entry" | "flyco_file" => {}
            "message" => match tag.role {
                Some("user") => prompts += 1,
                Some("assistant" | "tool" | "recap" | "turn_end") => {}
                _ => {
                    return Err(MayError::Protocol(
                        "the uploaded transcript carries a private record".to_owned(),
                    ));
                }
            },
            _ => {
                return Err(MayError::Protocol(
                    "the uploaded transcript carries a record a fresh import must not replay"
                        .to_owned(),
                ));
            }
        }
    }
    if prompts == 0 {
        return Err(MayError::Protocol(
            "the uploaded transcript commits no user prompts".to_owned(),
        ));
    }
    Ok(())
}

/// A local native resume's open: the checkpoint stream answers first —
/// a complete snapshot a peer already flushed wins over the handoff's
/// own upload — else the uploaded transcript imports under a fresh id.
/// The source name is never looked up against the local daemon.
///
/// # Errors
///
/// Returns [`MayError`] on a control-plane refusal, a missing or
/// invalid transcript, or a restore the daemon rejects.
async fn import_handoff(
    client: &MayClient,
    request: &StartRequest,
    model: &str,
    effort: Option<&str>,
    models: &[ModelOption],
    restore: RestoreHome<'_>,
    view: &flyco_core::HandoffView,
) -> Result<ImportedHandoff, MayError> {
    let RestoreHome { home, agent, api } = restore;
    let api = api.ok_or(MayError::Config(
        "a handoff import needs the checkpoint stream",
    ))?;
    let qualified = format!("flyco::{model}");
    let read = api
        .get_transcript(checkpoint::stream())
        .await
        .map_err(MayError::Control)?;
    // The count and the body must agree: a header naming batches with
    // nothing behind them, or a body without a count, is not a stream
    // to import over.
    if read.body.is_empty() != (read.batches == 0) {
        return Err(MayError::Protocol(
            "the checkpoint stream's count disagrees with its body".to_owned(),
        ));
    }
    let mut files = checkpoint::FileIndex::new();
    files.seed(&read.body)?;
    if let Some(dump) = checkpoint::decode(&read.body)? {
        // A newer complete snapshot already committed — the ordinary
        // machine-change restore applies, and the handoff's own upload
        // is never read.
        let session = restore_dump_session(
            client, request, models, home, agent, &qualified, effort, &dump,
        )
        .await?;
        return Ok(ImportedHandoff {
            session,
            seq: read.batches,
            files,
        });
    }
    // Nothing committed to the stream — the uploaded transcript is the
    // conversation, fetched once.
    let Some(bytes) = api
        .get_handoff_transcript()
        .await
        .map_err(MayError::Control)?
    else {
        return Err(MayError::Protocol(
            "the handoff announces a transcript that is not stored".to_owned(),
        ));
    };
    validate_import_dump(&bytes, &view.session_id)?;
    // The destination is a NEW session — `create_session`, never
    // `get_session` on the source name: a local id is not a remote
    // lookup.
    let fresh = client.create_session(&qualified, &request.workdir).await?;
    checkpoint::restore(home, &fresh, &bytes, agent).await?;
    let session = client.get_session(&fresh).await?.ok_or_else(|| {
        MayError::Protocol("the created session could not be read back".to_owned())
    })?;
    let session = reconcile_model(client, session, &qualified, effort).await?;
    let session = normalize_policy(client, session).await?;
    // The destination's own dump rides the stream immediately —
    // numbered from the batch count the first GET already read — so a
    // machine change before the first turn still has history.
    let Some(dump) = checkpoint::read(home, &fresh, agent).await? else {
        return Err(MayError::Protocol(
            "the restored session produced no checkpoint".to_owned(),
        ));
    };
    let (compact, included) = files.prepare(&dump.jsonl)?;
    let mut seq = read.batches;
    checkpoint::upload(api, &mut seq, &compact)
        .await
        .map_err(MayError::Control)?;
    files.confirm(included);
    Ok(ImportedHandoff {
        session,
        seq,
        files,
    })
}

/// A session May left running unattended approvals is normalized at
/// open: the boundary is flyco's, not the runtime's — the flag is
/// cleared and the readback checked before the session is offered.
async fn normalize_policy(
    client: &MayClient,
    session: client::ApiSession,
) -> Result<client::ApiSession, MayError> {
    if !session.runtime.as_ref().is_some_and(|runtime| runtime.yolo) {
        return Ok(session);
    }
    let patched = client
        .patch_session(
            &session.id,
            &client::SessionPatch {
                yolo: Some(false),
                ..client::SessionPatch::default()
            },
        )
        .await?;
    if patched.runtime.as_ref().is_none_or(|runtime| runtime.yolo) {
        return Err(MayError::Protocol(
            "the session kept unattended approvals after they were cleared".to_owned(),
        ));
    }
    Ok(patched)
}

/// A restored modes record's companions are checked against the bound
/// catalog before the restore PATCH leaves — a selector the account
/// does not run fails the resume, it is never sent upstream.
fn check_modes_companions(catalog: &[ModelOption], record: &MayModes) -> Result<(), MayError> {
    if let MayExecution::Fusion { sidekick_model } = &record.execution {
        flyco_core::may::check_may_companion(catalog, sidekick_model, None)
            .map_err(|error| MayError::Protocol(error.to_string()))?;
    }
    if let Some(truman) = &record.truman {
        if truman.prompt.trim().is_empty() {
            return Err(MayError::Protocol(
                "the restored Truman premise is empty".to_owned(),
            ));
        }
        flyco_core::may::check_may_companion(catalog, &truman.model, truman.effort.as_deref())
            .map_err(|error| MayError::Protocol(error.to_string()))?;
    }
    Ok(())
}

/// A session the daemon already runs must sit on the account's selected
/// model — quietly continuing on another one would bill the wrong
/// selection to the account. A stale same-machine session whose model
/// moved in the control plane while the daemon was away is reconciled
/// back to the authoritative selection via PATCH rather than stranded
/// on a mismatch error.
async fn reconcile_model(
    client: &MayClient,
    session: client::ApiSession,
    qualified: &str,
    effort: Option<&str>,
) -> Result<client::ApiSession, MayError> {
    let effort = effort.map(str::to_owned);
    if session.model == qualified && session.reasoning_effort == effort {
        return Ok(session);
    }
    // Model and effort are one authoritative selection: a stale override
    // the account no longer names is cleared (`null`) in the same
    // PATCH — the response is the readback, checked against what was
    // asked.
    let after = client
        .patch_session(
            &session.id,
            &client::SessionPatch {
                model: Some(qualified.to_owned()),
                reasoning_effort: Some(effort.clone()),
                ..client::SessionPatch::default()
            },
        )
        .await?;
    if after.model != qualified || after.reasoning_effort != effort {
        return Err(MayError::Protocol(format!(
            "the recorded session runs `{}` at `{:?}`, not the selected `{qualified}` at `{effort:?}`",
            after.model, after.reasoning_effort
        )));
    }
    Ok(after)
}

async fn emit(outputs: &mpsc::Sender<SessionOutput>, output: SessionOutput) -> bool {
    outputs.send(output).await.is_ok()
}

#[cfg(test)]
mod tests;
