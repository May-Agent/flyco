//! Resident bots — the attached session's own May bots, private to the
//! profile it runs in.
//!
//! A `Bots` read returns only the bots the attached profile owns and
//! whose approval policy escalates every gate to a human; `ChangeBot`
//! signs the exact sheet reviewed, and every actionable row answers to
//! an opaque per-open target, never a client-supplied id.

use serde::{Deserialize, Serialize};

/// The editable fields of a bot — nothing else is the client's.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayBotDraft {
    /// Display name.
    pub name: String,
    /// Persona instructions.
    pub persona: String,
    /// Explicit catalog model selector (`flyco::model`).
    pub model: String,
}

impl std::fmt::Debug for MayBotDraft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBotDraft(private)")
    }
}

/// A live bot's runtime state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayBotState {
    /// Enabled, waiting for inbox events.
    Idle,
    /// Actively processing.
    Running,
    /// Disabled by configuration.
    Disabled,
    /// Last run ended with an error.
    Error,
}

/// One bot row — the fields the UI lists, with the opaque target every
/// mutation and selection names.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayBot {
    /// Opaque per-open identity — never the native id.
    pub target: String,
    /// The bot's stable `word-word-word` agent directory id.
    pub agent_id: String,
    /// The draft fields as configured.
    pub draft: MayBotDraft,
    /// Whether its resident loop is enabled.
    pub enabled: bool,
    /// Current runtime state.
    pub state: MayBotState,
    /// Unconsumed inbox entries.
    pub pending_inbox: u64,
    /// Pending or escalated approvals.
    pub pending_approvals: u64,
    /// Running delegated workers.
    pub active_delegates: u64,
}

impl std::fmt::Debug for MayBot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBot(private)")
    }
}

/// Which panel of a selected bot to read.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayBotTab {
    /// The user <-> bot conversation.
    Messages,
    /// The bot's internal run trace.
    Trace,
    /// Its durable inbox.
    Inbox,
    /// Delegated workers.
    Delegates,
    /// Permission requests it routes.
    Approvals,
    /// Its proactive wake schedules.
    Schedules,
    /// Its memory tree.
    Memory,
    /// Memory's git history.
    History,
}

impl std::fmt::Debug for MayBotTab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBotTab(private)")
    }
}

/// A selected bot plus the panel to open — the opaque target, never the
/// native id.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayBotSelection {
    /// A listed bot's opaque target.
    pub target: String,
    /// The panel to read.
    pub tab: MayBotTab,
}

impl std::fmt::Debug for MayBotSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBotSelection(private)")
    }
}

/// One row of a selected bot's panel — only the fields the UI displays.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayBotEntry {
    /// One user <-> bot message.
    Message {
        /// `user` or `bot`.
        role: String,
        /// Message text.
        content: String,
        /// UTC timestamp.
        at: String,
    },
    /// One internal trace entry.
    Trace {
        /// Entry kind (`text`, `tool_call`, `tool_result`, ...).
        event: String,
        /// Trace body.
        content: String,
        /// UTC timestamp.
        at: String,
    },
    /// One inbox event.
    Inbox {
        /// Event kind (`user_message`, `schedule_wake`, ...).
        event: String,
        /// Sender display name, if any.
        sender: Option<String>,
        /// Event payload.
        content: String,
        /// UTC timestamp.
        at: String,
        /// Whether the bot consumed it already.
        consumed: bool,
    },
    /// One delegated worker.
    Delegate {
        /// Opaque per-open identity for `StopDelegate`.
        target: String,
        /// Its agent directory id.
        agent_id: String,
        /// Display label.
        name: String,
        /// Current status.
        status: MayBotDelegateStatus,
        /// Active shell command, if running one.
        command: Option<String>,
        /// Final or latest output.
        output: Option<String>,
        /// Accumulated runtime in milliseconds.
        elapsed_ms: u64,
        /// Prompt tokens consumed.
        prompt_tokens: u64,
        /// Completion tokens consumed.
        completion_tokens: u64,
    },
    /// One routed permission request.
    Approval {
        /// Opaque per-open identity for `Decide`.
        target: String,
        /// The gate it hit.
        gate: MayBotGate,
        /// `delegate` or `session`.
        requester_kind: String,
        /// The worker or session asking.
        requester_id: String,
        /// What is being requested.
        subject: String,
        /// The requester's reason, if any.
        reason: Option<String>,
        /// Current status.
        status: MayBotApprovalStatus,
        /// The bot's escalation note or denial reason.
        note: Option<String>,
    },
    /// One wake schedule.
    Schedule {
        /// Opaque per-open identity for `RemoveSchedule`.
        target: String,
        /// Display name.
        name: String,
        /// Wake message it enqueues.
        prompt: String,
        /// Cron expression for a cron schedule.
        cron: Option<String>,
        /// Fire time for a once schedule.
        run_at: Option<String>,
        /// Next fire time.
        next_fire: Option<String>,
        /// Whether active.
        enabled: bool,
    },
    /// One file in the bot's memory tree.
    Memory {
        /// Path under `memory/` (POSIX slashes).
        path: String,
        /// File contents.
        content: String,
    },
    /// One commit of the memory's git history.
    Commit {
        /// Commit SHA.
        sha: String,
        /// Author name.
        author: String,
        /// Subject line.
        subject: String,
        /// Full commit message.
        message: String,
        /// UTC timestamp.
        at: String,
    },
}

impl MayBotEntry {
    /// The panel this row belongs to — the request's tab must match it
    /// before the row's target is honoured.
    #[must_use]
    pub const fn tab(&self) -> MayBotTab {
        match self {
            Self::Message { .. } => MayBotTab::Messages,
            Self::Trace { .. } => MayBotTab::Trace,
            Self::Inbox { .. } => MayBotTab::Inbox,
            Self::Delegate { .. } => MayBotTab::Delegates,
            Self::Approval { .. } => MayBotTab::Approvals,
            Self::Schedule { .. } => MayBotTab::Schedules,
            Self::Memory { .. } => MayBotTab::Memory,
            Self::Commit { .. } => MayBotTab::History,
        }
    }
}

impl std::fmt::Debug for MayBotEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBotEntry(private)")
    }
}

/// The permission gate an approval request hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayBotGate {
    /// Unsandboxed terminal execution.
    Unsafe,
    /// An SSH connection.
    Ssh,
    /// Publishing an issue, pull request or comment.
    Publish,
    /// Granting write access to a host directory.
    Workspace,
}

/// A delegated worker's lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayBotDelegateStatus {
    /// Currently running.
    Running,
    /// Stopped with a persisted checkpoint.
    Stopped,
    /// Finished with a persisted checkpoint.
    Completed,
    /// Failed with a persisted checkpoint.
    Failed,
}

/// A routed approval request's resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MayBotApprovalStatus {
    /// Held for the bot's triage.
    PendingBot,
    /// Escalated to the human.
    Escalated,
    /// Approved.
    Approved,
    /// Denied.
    Denied,
}

/// The bots sheet — the session's own bots plus the selected panel.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MayBotSheet {
    /// Bound to this open, profile, every listed row and the selection.
    pub revision: String,
    /// The attached session's profile — never a client's choice.
    pub profile: String,
    /// The catalog models a bot may run (`flyco::model`).
    pub models: Vec<String>,
    /// The session's bots, stably ordered.
    pub bots: Vec<MayBot>,
    /// The selected bot and tab, if any.
    pub selected: Option<MayBotSelection>,
    /// The selected panel's rows — empty without a selection.
    pub entries: Vec<MayBotEntry>,
}

impl MayBotSheet {
    /// The sheet answers the asked selection exactly: same selected
    /// pair, an empty panel for `None`, and for `Some` exactly one
    /// listing row behind the target plus only that tab's entries.
    pub(crate) fn matches_selection(&self, selected: Option<&MayBotSelection>) -> bool {
        self.selected.as_ref() == selected
            && selected.map_or(self.entries.is_empty(), |selection| {
                self.bots
                    .iter()
                    .filter(|bot| bot.target == selection.target)
                    .count()
                    == 1
                    && self
                        .entries
                        .iter()
                        .all(|entry| entry.tab() == selection.tab)
            })
    }
}

impl std::fmt::Debug for MayBotSheet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBotSheet(private)")
    }
}

/// One mutation against the reviewed sheet.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MayBotChange {
    /// Create a bot from a fresh draft — it lands disabled.
    Create {
        /// The complete draft.
        draft: MayBotDraft,
    },
    /// Replace the selected bot's draft fields.
    Edit {
        /// The complete draft.
        draft: MayBotDraft,
    },
    /// Enable or disable the selected bot's resident loop.
    Enable {
        /// The new state.
        enabled: bool,
    },
    /// Remove the selected bot — only while disabled.
    Remove,
    /// Send the selected bot a private message.
    Message {
        /// The message body.
        content: String,
    },
    /// Approve or deny one listed approval request.
    Decide {
        /// The listed row's opaque target.
        target: String,
        /// Grant or refuse.
        approved: bool,
        /// Optional reason for a denial.
        reason: Option<String>,
    },
    /// Stop one listed delegate.
    StopDelegate {
        /// The listed row's opaque target.
        target: String,
    },
    /// Remove one listed schedule.
    RemoveSchedule {
        /// The listed row's opaque target.
        target: String,
    },
}

impl std::fmt::Debug for MayBotChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MayBotChange(private)")
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::may::{MayWorkspaceRequest, MayWorkspaceView};

    fn sheet(selected: Option<MayBotSelection>, entries: Vec<MayBotEntry>) -> MayBotSheet {
        MayBotSheet {
            revision: "r1".to_owned(),
            profile: "prof-1".to_owned(),
            models: vec!["flyco::m".to_owned()],
            bots: vec![MayBot {
                target: "t-own".to_owned(),
                agent_id: "agent-own".to_owned(),
                draft: MayBotDraft {
                    name: "Keeper".to_owned(),
                    persona: "p".to_owned(),
                    model: "flyco::m".to_owned(),
                },
                enabled: true,
                state: MayBotState::Idle,
                pending_inbox: 0,
                pending_approvals: 1,
                active_delegates: 0,
            }],
            selected,
            entries,
        }
    }

    fn view(sheet: MayBotSheet) -> MayWorkspaceView {
        MayWorkspaceView::Bots {
            sheet: Box::new(sheet),
        }
    }

    fn approval(target: &str) -> MayBotEntry {
        MayBotEntry::Approval {
            target: target.to_owned(),
            gate: MayBotGate::Unsafe,
            requester_kind: "delegate".to_owned(),
            requester_id: "w".to_owned(),
            subject: "rm".to_owned(),
            reason: None,
            status: MayBotApprovalStatus::PendingBot,
            note: None,
        }
    }

    #[test]
    fn may_bot_read_matches_only_the_requested_tab_and_owner() {
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        // The list read: empty panel, no selection — a stray entry in
        // an unselected sheet carries private detail it must not.
        let list = MayWorkspaceRequest::Bots { selected: None };
        assert!(list.accepts(&view(sheet(None, vec![]))));
        assert!(!list.accepts(&view(sheet(
            None,
            vec![MayBotEntry::Message {
                role: "bot".to_owned(),
                content: "hi".to_owned(),
                at: "1".to_owned(),
            }],
        ))));
        // A selected read: same pair, only the asked tab's entries.
        let read = MayWorkspaceRequest::Bots {
            selected: Some(selection.clone()),
        };
        assert!(read.accepts(&view(sheet(Some(selection), vec![approval("t-req")],))));
        assert!(!read.accepts(&view(sheet(
            Some(MayBotSelection {
                target: "t-own".to_owned(),
                tab: MayBotTab::Messages,
            }),
            vec![MayBotEntry::Trace {
                event: "tool_call".to_owned(),
                content: "call".to_owned(),
                at: "1".to_owned(),
            }],
        ))));
        // A selection the listing cannot name is not accepted.
        assert!(!read.accepts(&view(sheet(
            Some(MayBotSelection {
                target: "t-missing".to_owned(),
                tab: MayBotTab::Approvals,
            }),
            vec![],
        ))));
    }

    #[test]
    fn may_bot_remove_accepts_only_the_list_without_that_target() {
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        let remove = MayWorkspaceRequest::ChangeBot {
            revision: "r1".to_owned(),
            selected: Some(selection),
            change: Box::new(MayBotChange::Remove),
        };
        // The removed target listed again means the removal did not land.
        assert!(!remove.accepts(&view(sheet(None, vec![]))));
        let mut gone = sheet(None, vec![]);
        gone.bots.clear();
        assert!(remove.accepts(&view(gone)));
        // A removal never accepts a still-selected sheet either.
        assert!(!remove.accepts(&view(sheet(
            Some(MayBotSelection {
                target: "t-own".to_owned(),
                tab: MayBotTab::Approvals,
            }),
            vec![approval("t-req")],
        ))));
    }

    #[test]
    fn may_bot_create_and_decide_accept_the_signed_sheet() {
        let selection = MayBotSelection {
            target: "t-own".to_owned(),
            tab: MayBotTab::Approvals,
        };
        let create = MayWorkspaceRequest::ChangeBot {
            revision: "r1".to_owned(),
            selected: None,
            change: Box::new(MayBotChange::Create {
                draft: MayBotDraft {
                    name: "n".to_owned(),
                    persona: "p".to_owned(),
                    model: "m".to_owned(),
                },
            }),
        };
        assert!(create.accepts(&view(sheet(None, vec![]))));
        let decide = MayWorkspaceRequest::ChangeBot {
            revision: "r1".to_owned(),
            selected: Some(selection.clone()),
            change: Box::new(MayBotChange::Decide {
                target: "t-req".to_owned(),
                approved: true,
                reason: None,
            }),
        };
        assert!(decide.accepts(&view(sheet(Some(selection), vec![approval("t-req")],))));
        // The wrong child type or a dropped selection never accepts.
        assert!(!decide.accepts(&view(sheet(
            Some(MayBotSelection {
                target: "t-own".to_owned(),
                tab: MayBotTab::Schedules,
            }),
            vec![MayBotEntry::Schedule {
                target: "t-req".to_owned(),
                name: "wake".to_owned(),
                prompt: "p".to_owned(),
                cron: None,
                run_at: None,
                next_fire: None,
                enabled: true,
            }],
        ))));
        assert!(!decide.accepts(&view(sheet(None, vec![]))));
    }
}
