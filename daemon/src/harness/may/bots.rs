//! Resident bots for the attached profile — a private workspace sheet.
//!
//! `GET /api/bots` yields only rows bound to the session's real profile,
//! on an explicit catalog model, with every approval gate set to
//! `always_escalate` — a bot another profile owns, or one configured to
//! triage or auto-approve, is never listed and never addressable. Each
//! row answers to an opaque per-open target; child rows (delegates,
//! approvals, schedules) answer to targets scoped by the parent bot, and
//! every mutation re-reads under the write gate, signs the revision it
//! reviewed, and re-checks the budget gate before a POST leaves.

use serde::Deserialize;
use serde_json::json;

use flyco_core::may::{
    MayBot, MayBotApprovalStatus, MayBotChange, MayBotDelegateStatus, MayBotDraft, MayBotEntry,
    MayBotGate, MayBotSelection, MayBotSheet, MayBotState, MayBotTab, MayReply,
};

use super::client::REQUEST_BUDGET;
use super::profiles::{ApiOk, notify_bots_changed};
use super::rules::{attached_parent, safe_segment};
use super::work::identity_of;
use super::{MayActions, MayError};

/// `GET /api/bots` — the native row, kept raw so the revision signs the
/// config exactly as May holds it.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotRow {
    id: String,
    agent_id: String,
    name: String,
    persona: Option<String>,
    model: Option<String>,
    profile_id: Option<String>,
    enabled: bool,
    run_state: MayBotState,
    approval_policy: BotApprovalPolicy,
    pending_inbox: u64,
    pending_approvals: u64,
    active_delegates: u64,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotApprovalPolicy {
    unsafe_cmd: String,
    ssh: String,
    publish: String,
    workspace: String,
}

impl BotApprovalPolicy {
    /// The only policy flyco surfaces: every gate goes to a human.
    fn always_escalates(&self) -> bool {
        [&self.unsafe_cmd, &self.ssh, &self.publish, &self.workspace]
            .iter()
            .all(|policy| policy.as_str() == "always_escalate")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessageRow {
    bot_id: String,
    role: String,
    content: String,
    ts_utc: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TraceRow {
    bot_id: String,
    kind: String,
    content: String,
    ts_utc: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InboxRow {
    bot_id: String,
    kind: String,
    sender_name: Option<String>,
    body: String,
    ts_utc: String,
    consumed_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DelegateRow {
    agent_id: String,
    bot_id: String,
    name: String,
    status: MayBotDelegateStatus,
    active_command: Option<String>,
    last_output: Option<String>,
    elapsed_ms: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalRow {
    request_id: String,
    bot_id: String,
    requester_kind: String,
    requester_id: String,
    gate: MayBotGate,
    subject: String,
    reason: Option<String>,
    status: MayBotApprovalStatus,
    decision_note: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScheduleRow {
    id: String,
    bot_id: String,
    name: String,
    cron_expression: Option<String>,
    run_at: Option<String>,
    prompt: String,
    enabled: bool,
    next_fire_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemoryNode {
    path: String,
    is_dir: bool,
    content: Option<String>,
    children: Vec<Self>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitRow {
    sha: String,
    subject: String,
    message: String,
    author: String,
    timestamp: String,
}

/// A `Result<T, MayReply>` inside a request path — `Ok` yields the
/// value, `Err` returns the refusal as this function's reply.
macro_rules! or_refuse {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(reply) => return Ok(*reply),
        }
    };
}

/// The matched listing: the rows this open may see, every other row
/// for ambiguity checks, and the opaque-view rows in display order.
struct Bots {
    /// The attached profile — the only `profileId` accepted.
    profile: String,
    /// Catalog models a draft may name (`flyco::id`).
    models: Vec<String>,
    /// Every row the daemon answered — ambiguity resolution must see
    /// the rows the filter hides too.
    all: Vec<BotRow>,
    /// The owned, managed rows, each with its raw JSON for the revision.
    matched: Vec<(BotRow, serde_json::Value)>,
}

impl Bots {
    /// The bots sheet's signed revision — open, profile, every matched
    /// raw row (`updatedAt` included) in stable order, the selection
    /// and the selected panel's entries.
    fn revision(
        &self,
        ctx: &super::work::WorkContext,
        selected: Option<&MayBotSelection>,
        entries: &[MayBotEntry],
    ) -> String {
        let mut rows: Vec<&serde_json::Value> = self.matched.iter().map(|(_, raw)| raw).collect();
        rows.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
        identity_of(&json!([
            ctx.instance,
            ctx.session,
            self.profile,
            "bots",
            rows,
            selected,
            entries
        ]))
    }

    /// The bot an opaque target names — identity-bound to this open.
    fn find(&self, ctx: &super::work::WorkContext, target: &str) -> Result<&BotRow, Box<MayReply>> {
        self.matched
            .iter()
            .map(|(row, _)| row)
            .find(|row| self.target(ctx, row.id.as_str()) == target)
            .ok_or_else(|| Box::new(MayReply::refused("the bot is not in this listing")))
    }

    /// The bot a mutating selection names — unambiguous and
    /// path-safe, or a refusal.
    fn selected(
        &self,
        ctx: &super::work::WorkContext,
        selected: Option<&MayBotSelection>,
    ) -> Result<&BotRow, Box<MayReply>> {
        let Some(selection) = selected else {
            return Err(Box::new(MayReply::refused(
                "the change needs a selected bot",
            )));
        };
        let bot = self.find(ctx, &selection.target)?;
        if !self.unambiguous(bot) {
            return Err(Box::new(MayReply::refused(
                "the bot's identity is ambiguous",
            )));
        }
        if !safe_segment(&bot.id) {
            return Err(Box::new(MayReply::refused(
                "the bot id is not a safe path segment",
            )));
        }
        Ok(bot)
    }

    /// The opaque target for one row — bound to open, session, profile.
    fn target(&self, ctx: &super::work::WorkContext, id: &str) -> String {
        identity_of(&json!([ctx.instance, ctx.session, self.profile, "bot", id]))
    }

    /// A child's opaque target — scoped to its parent bot's id.
    fn child(&self, ctx: &super::work::WorkContext, bot: &BotRow, kind: &str, id: &str) -> String {
        identity_of(&json!([
            ctx.instance,
            ctx.session,
            self.profile,
            "bot",
            bot.id,
            kind,
            id
        ]))
    }

    /// May resolves `/api/bots/{id}` by id, name or agent id — a row
    /// whose identifier collides with another row's name or agent id
    /// could answer for the wrong bot, so it is refused, never written.
    fn unambiguous(&self, row: &BotRow) -> bool {
        self.all
            .iter()
            .filter(|other| other.id != row.id)
            .all(|other| other.name != row.id && other.agent_id != row.id)
    }

    /// The view rows — targets minted per open.
    fn view_rows(&self, ctx: &super::work::WorkContext) -> Vec<MayBot> {
        let mut bots: Vec<MayBot> = self
            .matched
            .iter()
            .map(|(row, _)| MayBot {
                target: self.target(ctx, row.id.as_str()),
                agent_id: row.agent_id.clone(),
                draft: MayBotDraft {
                    name: row.name.clone(),
                    persona: row.persona.clone().unwrap_or_default(),
                    model: row.model.clone().unwrap_or_default(),
                },
                enabled: row.enabled,
                state: row.run_state,
                pending_inbox: row.pending_inbox,
                pending_approvals: row.pending_approvals,
                active_delegates: row.active_delegates,
            })
            .collect();
        bots.sort_by(|left, right| left.draft.name.cmp(&right.draft.name));
        bots
    }
}

/// The memory tree flattened to `path → content` pairs — a directory
/// node yields no row; only files do.
fn flatten_memory(node: &MemoryNode, files: &mut Vec<(String, String)>) {
    if node.is_dir {
        for child in &node.children {
            flatten_memory(child, files);
        }
    } else if let Some(content) = &node.content {
        files.push((node.path.clone(), content.clone()));
    }
}

/// `GET /api/bots` — only rows bound to this session's profile, on an
/// explicit catalog model, with every gate `always_escalate`.
async fn listing(actions: &MayActions) -> Result<Bots, MayError> {
    let parent = attached_parent(actions).await?;
    let models: Vec<String> = actions
        .models
        .iter()
        .map(|model| format!("flyco::{}", model.id))
        .collect();
    let raw: Vec<serde_json::Value> = actions
        .client
        .call("GET", "/api/bots", None, REQUEST_BUDGET, "list bots")
        .await?;
    let mut all = Vec::new();
    let mut matched = Vec::new();
    let mut ids = std::collections::HashMap::<String, usize>::new();
    for value in &raw {
        if let Some(id) = value["id"].as_str() {
            *ids.entry(id.to_owned()).or_default() += 1;
        }
    }
    for value in raw {
        let row: BotRow = serde_json::from_value(value.clone())
            .map_err(|_| MayError::Protocol("a bot row failed to parse".to_owned()))?;
        let owned = row.profile_id.as_deref() == Some(parent.profile.as_str());
        let managed = row
            .model
            .as_deref()
            .is_some_and(|model| models.iter().any(|m| m.as_str() == model))
            && row.approval_policy.always_escalates();
        // A duplicated native id resolves ambiguously everywhere May
        // takes it — `/api/bots/{id}` cannot name it for us either.
        let unique = ids.get(row.id.as_str()).copied() == Some(1);
        let usable = safe_segment(&row.id);
        all.push(row.clone());
        if owned && managed && unique && usable {
            matched.push((row, value));
        }
    }
    Ok(Bots {
        profile: parent.profile,
        models,
        all,
        matched,
    })
}

/// Every row's `bot_id` must be the row we asked about — a daemon that
/// mixes two bots' rows fails closed.
fn owned<'a, T: Deserialize<'a> + 'a, F: Fn(&T) -> &str>(
    rows: Vec<T>,
    bot: &BotRow,
    bot_id_of: F,
) -> Result<Vec<T>, MayError> {
    if rows.iter().any(|row| bot_id_of(row) != bot.id) {
        return Err(MayError::Protocol(
            "a bot panel returned another bot's rows".to_owned(),
        ));
    }
    Ok(rows)
}

/// One subroute's rows — `GET /api/bots/{id}/{tab}` — every row must
/// carry this bot's `bot_id`.
async fn panel_rows<T: serde::de::DeserializeOwned>(
    ctx: &super::work::WorkContext,
    bot: &BotRow,
    sub: &str,
    context: &'static str,
    bot_id_of: impl Fn(&T) -> &str,
) -> Result<Vec<T>, MayError> {
    let rows: Vec<T> = ctx
        .client
        .call(
            "GET",
            &format!("/api/bots/{}/{sub}", bot.id),
            None,
            REQUEST_BUDGET,
            context,
        )
        .await?;
    owned(rows, bot, bot_id_of)
}

/// One selected panel — its display rows plus the opaque child
/// handle → verified native id map the mutating paths translate
/// through. Only approvals, delegates and schedules mint handles.
struct Panel {
    /// The bot this panel was read for — every entry's `bot_id`.
    bot: Option<BotRow>,
    entries: Vec<MayBotEntry>,
    ids: std::collections::HashMap<String, String>,
}

impl Panel {
    /// An empty panel — the `None` selection's read.
    fn empty() -> Self {
        Self {
            bot: None,
            entries: Vec::new(),
            ids: std::collections::HashMap::new(),
        }
    }

    /// The verified native id an opaque child handle names — only
    /// handles minted by THIS panel resolve.
    fn native(&self, target: &str) -> Result<&String, Box<MayReply>> {
        self.ids
            .get(target)
            .ok_or_else(|| Box::new(MayReply::refused("the handle is not in this listing")))
    }
}

/// A handle's native id is recorded while the row is mapped — a
/// duplicated or path-unsafe native id fails the whole panel.
fn handle(
    ctx: &super::work::WorkContext,
    listing: &Bots,
    bot: &BotRow,
    kind: &str,
    native: &str,
    ids: &mut std::collections::HashMap<String, String>,
) -> Result<String, MayError> {
    if !safe_segment(native) {
        return Err(MayError::Protocol(
            "a bot child id is not a safe path segment".to_owned(),
        ));
    }
    let target = listing.child(ctx, bot, kind, native);
    if ids.values().any(|seen| seen == native) {
        return Err(MayError::Protocol(
            "a bot child id is not unique".to_owned(),
        ));
    }
    ids.insert(target.clone(), native.to_owned());
    Ok(target)
}

/// Delegates — one row each, target minted by `agent_id`.
async fn delegate_entries(
    ctx: &super::work::WorkContext,
    listing: &Bots,
    bot: &BotRow,
    ids: &mut std::collections::HashMap<String, String>,
) -> Result<Vec<MayBotEntry>, MayError> {
    panel_rows::<DelegateRow>(ctx, bot, "delegates", "bot delegates", |row| &row.bot_id)
        .await?
        .into_iter()
        .map(|row| {
            Ok(MayBotEntry::Delegate {
                target: handle(ctx, listing, bot, "delegate", &row.agent_id, ids)?,
                agent_id: row.agent_id.clone(),
                name: row.name,
                status: row.status,
                command: row.active_command,
                output: row.last_output,
                elapsed_ms: row.elapsed_ms,
                prompt_tokens: row.prompt_tokens,
                completion_tokens: row.completion_tokens,
            })
        })
        .collect()
}

/// Approvals — human-review gates only; requester and decision fields
/// come through typed, never the raw payload.
async fn approval_entries(
    ctx: &super::work::WorkContext,
    listing: &Bots,
    bot: &BotRow,
    ids: &mut std::collections::HashMap<String, String>,
) -> Result<Vec<MayBotEntry>, MayError> {
    panel_rows::<ApprovalRow>(ctx, bot, "approvals", "bot approvals", |row| &row.bot_id)
        .await?
        .into_iter()
        .map(|row| {
            Ok(MayBotEntry::Approval {
                target: handle(ctx, listing, bot, "approval", &row.request_id, ids)?,
                gate: row.gate,
                requester_kind: row.requester_kind,
                requester_id: row.requester_id,
                subject: row.subject,
                reason: row.reason,
                status: row.status,
                note: row.decision_note,
            })
        })
        .collect()
}

/// The memory tree flattened to `path → content` rows — data only.
async fn memory_entries(
    ctx: &super::work::WorkContext,
    bot: &BotRow,
) -> Result<Vec<MayBotEntry>, MayError> {
    let root: MemoryNode = ctx
        .client
        .call(
            "GET",
            &format!("/api/bots/{}/memory", bot.id),
            None,
            REQUEST_BUDGET,
            "bot memory",
        )
        .await?;
    let mut files = Vec::new();
    flatten_memory(&root, &mut files);
    Ok(files
        .into_iter()
        .map(|(path, content)| MayBotEntry::Memory { path, content })
        .collect())
}

/// The selected panel — entries plus verified child handles.
async fn panel(
    ctx: &super::work::WorkContext,
    listing: &Bots,
    bot: &BotRow,
    tab: MayBotTab,
) -> Result<Panel, MayError> {
    let mut ids = std::collections::HashMap::new();
    let entries = match tab {
        MayBotTab::Messages => {
            panel_rows::<MessageRow>(ctx, bot, "messages", "bot messages", |row| &row.bot_id)
                .await?
                .into_iter()
                .map(|row| MayBotEntry::Message {
                    role: row.role,
                    content: row.content,
                    at: row.ts_utc,
                })
                .collect()
        }
        MayBotTab::Trace => {
            panel_rows::<TraceRow>(ctx, bot, "trace", "bot trace", |row| &row.bot_id)
                .await?
                .into_iter()
                .map(|row| MayBotEntry::Trace {
                    event: row.kind,
                    content: row.content,
                    at: row.ts_utc,
                })
                .collect()
        }
        MayBotTab::Inbox => {
            panel_rows::<InboxRow>(ctx, bot, "inbox", "bot inbox", |row| &row.bot_id)
                .await?
                .into_iter()
                .map(|row| MayBotEntry::Inbox {
                    event: row.kind,
                    sender: row.sender_name,
                    content: row.body,
                    at: row.ts_utc,
                    consumed: row.consumed_at.is_some(),
                })
                .collect()
        }
        MayBotTab::Delegates => delegate_entries(ctx, listing, bot, &mut ids).await?,
        MayBotTab::Approvals => approval_entries(ctx, listing, bot, &mut ids).await?,
        MayBotTab::Schedules => {
            panel_rows::<ScheduleRow>(ctx, bot, "schedules", "bot schedules", |row| &row.bot_id)
                .await?
                .into_iter()
                .map(|row| {
                    Ok(MayBotEntry::Schedule {
                        target: handle(ctx, listing, bot, "schedule", &row.id, &mut ids)?,
                        name: row.name,
                        prompt: row.prompt,
                        cron: row.cron_expression,
                        run_at: row.run_at,
                        next_fire: row.next_fire_at,
                        enabled: row.enabled,
                    })
                })
                .collect::<Result<_, MayError>>()?
        }
        MayBotTab::Memory => memory_entries(ctx, bot).await?,
        MayBotTab::History => {
            let rows: Vec<CommitRow> = ctx
                .client
                .call(
                    "GET",
                    &format!("/api/bots/{}/memory/history", bot.id),
                    None,
                    REQUEST_BUDGET,
                    "bot memory history",
                )
                .await?;
            rows.into_iter()
                .map(|row| MayBotEntry::Commit {
                    sha: row.sha,
                    author: row.author,
                    subject: row.subject,
                    message: row.message,
                    at: row.timestamp,
                })
                .collect()
        }
    };
    Ok(Panel {
        bot: Some(bot.clone()),
        entries,
        ids,
    })
}

/// The sheet reply for a held listing — reads only the asked panel.
async fn render(
    ctx: &super::work::WorkContext,
    bots: Bots,
    selected: Option<&MayBotSelection>,
) -> Result<MayReply, MayError> {
    let panel = if let Some(selection) = selected {
        let bot = or_refuse!(bots.find(ctx, &selection.target));
        if !bots.unambiguous(bot) {
            return Ok(MayReply::refused("the bot's identity is ambiguous"));
        }
        panel(ctx, &bots, bot, selection.tab).await?
    } else {
        Panel::empty()
    };
    let view_rows = bots.view_rows(ctx);
    let revision = bots.revision(ctx, selected, &panel.entries);
    Ok(MayReply::Workspace {
        view: flyco_core::may::MayWorkspaceView::Bots {
            sheet: Box::new(MayBotSheet {
                revision,
                profile: bots.profile,
                models: bots.models,
                bots: view_rows,
                selected: selected.cloned(),
                entries: panel.entries,
            }),
        },
    })
}

/// The sheet — list plus, when selected, the requested panel only.
async fn sheet(
    actions: &MayActions,
    selected: Option<&MayBotSelection>,
) -> Result<MayReply, MayError> {
    let ctx = actions.work();
    render(&ctx, listing(actions).await?, selected).await
}

/// The `checked_draft` gate every name-bearing write passes first —
/// a blank draft never reaches the wire.
fn checked_draft(before: &Bots, draft: &MayBotDraft) -> Result<(), Box<MayReply>> {
    if draft.name.trim().is_empty() {
        return Err(Box::new(MayReply::refused("a bot needs a name")));
    }
    if !before.models.iter().any(|model| model == &draft.model) {
        return Err(Box::new(MayReply::refused(
            "the model is not in this account's catalog",
        )));
    }
    // A name that is another row's native id resolves ambiguously —
    // `/api/bots/{name}` would name two bots at once.
    if before
        .all
        .iter()
        .any(|row| row.id == draft.name.trim() && row.name != draft.name.trim())
    {
        return Err(Box::new(MayReply::refused(
            "the name resolves to another bot",
        )));
    }
    Ok(())
}

/// `POST /api/bots` — disabled, this profile, every gate human-only;
/// the listing readback must carry the new row exactly.
async fn create_bot(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    before: &Bots,
    draft: &MayBotDraft,
) -> Result<MayReply, MayError> {
    let body = json!({
        "name": draft.name.trim(),
        "persona": draft.persona,
        "model": draft.model,
        "profileId": before.profile,
        "enabled": false,
        "approvalPolicy": {
            "unsafeCmd": "always_escalate",
            "ssh": "always_escalate",
            "publish": "always_escalate",
            "workspace": "always_escalate",
        },
    });
    let created: BotRow = ctx
        .client
        .call(
            "POST",
            "/api/bots",
            Some(body.to_string().into()),
            REQUEST_BUDGET,
            "create bot",
        )
        .await?;
    if !created.approval_policy.always_escalates()
        || created.profile_id.as_deref() != Some(before.profile.as_str())
        || created.enabled
    {
        return Ok(MayReply::refused("the new bot did not persist as written"));
    }
    let after = listing(actions).await?;
    let confirmed = after.profile == before.profile
        && !before.all.iter().any(|row| row.id == created.id)
        && after.matched.iter().any(|(row, _)| {
            row.id == created.id
                && !row.enabled
                && row.name == draft.name.trim()
                && row.persona.as_deref() == Some(draft.persona.as_str())
                && row.model.as_deref() == Some(draft.model.as_str())
                && row.approval_policy.always_escalates()
        });
    if !confirmed {
        return Ok(MayReply::refused("the new bot did not persist as written"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, after, None).await
}

/// `PATCH /api/bots/{id}` — draft fields only; identity, enabled and
/// the human-only policy must survive untouched.
async fn edit_bot(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    before: &Bots,
    selected: Option<&MayBotSelection>,
    bot: &BotRow,
    draft: &MayBotDraft,
) -> Result<MayReply, MayError> {
    let body = json!({
        "name": draft.name.trim(),
        "persona": draft.persona,
        "model": draft.model,
    });
    let updated: BotRow = ctx
        .client
        .call(
            "PATCH",
            &format!("/api/bots/{}", bot.id),
            Some(body.to_string().into()),
            REQUEST_BUDGET,
            "edit bot",
        )
        .await?;
    if updated.id != bot.id
        || !updated.approval_policy.always_escalates()
        || updated.enabled != bot.enabled
    {
        return Ok(MayReply::refused("the edit changed the wrong bot"));
    }
    let after = listing(actions).await?;
    let confirmed = after.profile == before.profile
        && after.matched.iter().any(|(row, _)| {
            row.id == bot.id
                && row.name == draft.name.trim()
                && row.persona.as_deref() == Some(draft.persona.as_str())
                && row.model.as_deref() == Some(draft.model.as_str())
                && row.enabled == bot.enabled
        });
    if !confirmed {
        return Ok(MayReply::refused("the edit did not persist as written"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, after, selected).await
}

/// `PATCH {enabled}` — the ack and the listing must carry the flip.
async fn toggle_bot(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    before: &Bots,
    selected: Option<&MayBotSelection>,
    bot: &BotRow,
    enabled: bool,
) -> Result<MayReply, MayError> {
    let updated: BotRow = ctx
        .client
        .call(
            "PATCH",
            &format!("/api/bots/{}", bot.id),
            Some(json!({"enabled": enabled}).to_string().into()),
            REQUEST_BUDGET,
            "toggle bot",
        )
        .await?;
    if updated.id != bot.id || updated.enabled != enabled {
        return Ok(MayReply::refused("the toggle changed the wrong bot"));
    }
    let after = listing(actions).await?;
    let confirmed = after.profile == before.profile
        && after
            .matched
            .iter()
            .any(|(row, _)| row.id == bot.id && row.enabled == enabled);
    if !confirmed {
        return Ok(MayReply::refused("the toggle did not persist"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, after, selected).await
}

/// `DELETE /api/bots/{id}` — only while disabled, and the listing must
/// lose the row.
async fn remove_bot(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    before: &Bots,
    bot: &BotRow,
) -> Result<MayReply, MayError> {
    let ack: ApiOk = ctx
        .client
        .call(
            "DELETE",
            &format!("/api/bots/{}", bot.id),
            None,
            REQUEST_BUDGET,
            "remove bot",
        )
        .await?;
    if !ack.ok {
        return Ok(MayReply::refused("the daemon did not confirm the removal"));
    }
    let after = listing(actions).await?;
    if after.profile != before.profile || after.all.iter().any(|row| row.id == bot.id) {
        return Ok(MayReply::refused("the bot is still listed"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, after, None).await
}

/// `POST /api/bots/{id}/messages` — the chat ack must echo this bot
/// and the exact content.
async fn message_bot(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    before: &Bots,
    selected: Option<&MayBotSelection>,
    bot: &BotRow,
    content: &str,
) -> Result<MayReply, MayError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Ok(MayReply::refused("the message is empty"));
    }
    let message: MessageRow = ctx
        .client
        .call(
            "POST",
            &format!("/api/bots/{}/messages", bot.id),
            Some(json!({"content": trimmed}).to_string().into()),
            REQUEST_BUDGET,
            "bot message",
        )
        .await?;
    if message.bot_id != bot.id || message.role != "user" || message.content != trimmed {
        return Ok(MayReply::refused("the message ack names another bot"));
    }
    let after = listing(actions).await?;
    if after.profile != before.profile {
        return Ok(MayReply::refused("the bots sheet changed"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, after, selected).await
}

/// `POST /api/bots/{id}/approvals/{requestId}` — only a handle this
/// panel signed, on the approvals tab and still open.
async fn decide_approval(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    selected: Option<&MayBotSelection>,
    panel: &Panel,
    target: &str,
    approved: bool,
    reason: Option<&str>,
) -> Result<MayReply, MayError> {
    let bot = panel.bot.as_ref().expect("a decide has a selected bot");
    let entry = or_refuse!(
        panel
            .entries
            .iter()
            .find(|entry| matches!(entry, MayBotEntry::Approval { target: t, .. } if t == target))
            .ok_or_else(|| Box::new(MayReply::refused("the approval is not in this listing")))
    );
    let MayBotEntry::Approval { status, .. } = entry else {
        return Ok(MayReply::refused("the approval is not in this listing"));
    };
    if !matches!(
        status,
        MayBotApprovalStatus::PendingBot | MayBotApprovalStatus::Escalated
    ) {
        return Ok(MayReply::refused("the approval is already decided"));
    }
    let request_id = or_refuse!(panel.native(target));
    let decided: ApprovalRow = ctx
        .client
        .call(
            "POST",
            &format!("/api/bots/{}/approvals/{request_id}", bot.id),
            Some(
                json!({"approved": approved, "reason": reason})
                    .to_string()
                    .into(),
            ),
            REQUEST_BUDGET,
            "decide bot approval",
        )
        .await?;
    let wanted = if approved {
        MayBotApprovalStatus::Approved
    } else {
        MayBotApprovalStatus::Denied
    };
    if decided.request_id != *request_id || !decided.bot_id.eq(&bot.id) || decided.status != wanted
    {
        return Ok(MayReply::refused(
            "the decision landed on the wrong approval",
        ));
    }
    let remaining =
        panel_rows::<ApprovalRow>(ctx, bot, "approvals", "bot approvals", |row| &row.bot_id)
            .await?;
    if !remaining
        .iter()
        .any(|row| row.request_id == *request_id && row.status == wanted)
    {
        return Ok(MayReply::refused("the decision did not persist"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, listing(actions).await?, selected).await
}

/// `POST /api/bots/{id}/delegates/{agentId}/stop` — only a handle
/// this panel signed, on the delegates tab and running. Native
/// cancellation is asynchronous — the ack is an acceptance, never a
/// stopped state.
async fn stop_delegate(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    selected: Option<&MayBotSelection>,
    panel: &Panel,
    target: &str,
) -> Result<MayReply, MayError> {
    let bot = panel.bot.as_ref().expect("a decide has a selected bot");
    let entry = or_refuse!(
        panel
            .entries
            .iter()
            .find(|entry| matches!(entry, MayBotEntry::Delegate { target: t, .. } if t == target))
            .ok_or_else(|| Box::new(MayReply::refused("the delegate is not in this listing")))
    );
    let MayBotEntry::Delegate { status, .. } = entry else {
        return Ok(MayReply::refused("the delegate is not in this listing"));
    };
    if *status != MayBotDelegateStatus::Running {
        return Ok(MayReply::refused("the delegate is not running"));
    }
    let agent_id = or_refuse!(panel.native(target));
    let stopped: DelegateRow = ctx
        .client
        .call(
            "POST",
            &format!("/api/bots/{}/delegates/{agent_id}/stop", bot.id),
            None,
            REQUEST_BUDGET,
            "stop bot delegate",
        )
        .await?;
    if !stopped.bot_id.eq(&bot.id) || stopped.agent_id != *agent_id {
        return Ok(MayReply::refused("the stop ack names another delegate"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, listing(actions).await?, selected).await
}

/// `DELETE /api/bots/{id}/schedules/{scheduleId}` — only a handle
/// this panel signed, on the schedules tab; `{"ok":true}` alone is
/// not a removal — the subroute must lose the row.
async fn remove_schedule(
    actions: &MayActions,
    ctx: &super::work::WorkContext,
    selected: Option<&MayBotSelection>,
    panel: &Panel,
    target: &str,
) -> Result<MayReply, MayError> {
    let bot = panel
        .bot
        .as_ref()
        .expect("a schedule removal has a selected bot");
    if !panel
        .entries
        .iter()
        .any(|entry| matches!(entry, MayBotEntry::Schedule { target: t, .. } if t == target))
    {
        return Ok(MayReply::refused("the schedule is not in this listing"));
    }
    let schedule_id = or_refuse!(panel.native(target));
    let ack: ApiOk = ctx
        .client
        .call(
            "DELETE",
            &format!("/api/bots/{}/schedules/{schedule_id}", bot.id),
            None,
            REQUEST_BUDGET,
            "remove bot schedule",
        )
        .await?;
    if !ack.ok {
        return Ok(MayReply::refused("the daemon did not confirm the removal"));
    }
    let remaining =
        panel_rows::<ScheduleRow>(ctx, bot, "schedules", "bot schedules", |row| &row.bot_id)
            .await?;
    if remaining.iter().any(|row| row.id == *schedule_id) {
        return Ok(MayReply::refused("the schedule is still listed"));
    }
    notify_bots_changed(ctx).await?;
    render(ctx, listing(actions).await?, selected).await
}

/// One bot change — every path signs the listing AND the selected
/// panel under the write gate, and refuses what the readback
/// cannot confirm. No child fetch lands between the revision check
/// and dispatch — the panel the client signed is the only one read.
async fn apply(
    actions: &MayActions,
    revision: &str,
    selected: Option<&MayBotSelection>,
    change: &MayBotChange,
) -> Result<MayReply, MayError> {
    let _gate = actions.write_gate.lock().await;
    let ctx = actions.work();
    let before = listing(actions).await?;
    let panel = if let Some(selection) = selected {
        let bot = or_refuse!(before.selected(&ctx, selected));
        panel(&ctx, &before, bot, selection.tab).await?
    } else {
        Panel::empty()
    };
    if before.revision(&ctx, selected, &panel.entries) != revision {
        return Ok(MayReply::refused(
            "the bots sheet changed — review it again before writing",
        ));
    }
    if actions.budget_paused() {
        return Ok(MayReply::refused(
            "the session is budget-paused — its model gateway is shut",
        ));
    }
    match change {
        MayBotChange::Create { draft } => {
            if selected.is_some() {
                return Ok(MayReply::refused("a new bot keeps no selection"));
            }
            or_refuse!(checked_draft(&before, draft));
            create_bot(actions, &ctx, &before, draft).await
        }
        MayBotChange::Edit { draft } => {
            let bot = or_refuse!(before.selected(&ctx, selected));
            or_refuse!(checked_draft(&before, draft));
            edit_bot(actions, &ctx, &before, selected, bot, draft).await
        }
        MayBotChange::Enable { enabled } => {
            let bot = or_refuse!(before.selected(&ctx, selected));
            toggle_bot(actions, &ctx, &before, selected, bot, *enabled).await
        }
        MayBotChange::Remove => {
            let bot = or_refuse!(before.selected(&ctx, selected));
            if bot.enabled {
                return Ok(MayReply::refused(
                    "a bot must be disabled before it is removed",
                ));
            }
            remove_bot(actions, &ctx, &before, bot).await
        }
        MayBotChange::Message { content } => {
            let bot = or_refuse!(before.selected(&ctx, selected));
            message_bot(actions, &ctx, &before, selected, bot, content).await
        }
        MayBotChange::Decide {
            target,
            approved,
            reason,
        } => {
            let selection =
                or_refuse!(selected.ok_or_else(|| {
                    Box::new(MayReply::refused("the change needs a selected bot"))
                }));
            if selection.tab != MayBotTab::Approvals {
                return Ok(MayReply::refused("the handle is not on this panel"));
            }
            decide_approval(
                actions,
                &ctx,
                selected,
                &panel,
                target,
                *approved,
                reason.as_deref(),
            )
            .await
        }
        MayBotChange::StopDelegate { target } => {
            let selection =
                or_refuse!(selected.ok_or_else(|| {
                    Box::new(MayReply::refused("the change needs a selected bot"))
                }));
            if selection.tab != MayBotTab::Delegates {
                return Ok(MayReply::refused("the handle is not on this panel"));
            }
            stop_delegate(actions, &ctx, selected, &panel, target).await
        }
        MayBotChange::RemoveSchedule { target } => {
            let selection =
                or_refuse!(selected.ok_or_else(|| {
                    Box::new(MayReply::refused("the change needs a selected bot"))
                }));
            if selection.tab != MayBotTab::Schedules {
                return Ok(MayReply::refused("the handle is not on this panel"));
            }
            remove_schedule(actions, &ctx, selected, &panel, target).await
        }
    }
}

/// The workspace's bot requests.
///
/// # Errors
///
/// Returns [`MayError`] when the daemon refuses or fails the call.
pub(super) async fn perform(
    actions: &MayActions,
    request: &flyco_core::may::MayWorkspaceRequest,
) -> Result<MayReply, MayError> {
    use flyco_core::may::MayWorkspaceRequest as Request;
    match request {
        Request::Bots { selected } => sheet(actions, selected.as_ref()).await,
        Request::ChangeBot {
            revision,
            selected,
            change,
        } => apply(actions, revision, selected.as_ref(), change).await,
        _ => Err(MayError::Unsupported("not a bots request")),
    }
}
