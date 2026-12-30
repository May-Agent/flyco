//! The automation sheet — the daemon's `/api/sleep` state and the
//! scheduled tasks this session created. Sleep is daemon-wide but the
//! sheet never shows another session's origin; schedules are filtered
//! to the attached session inside its real profile, targeted only
//! through the opaque ids a listing issues, and every mutation is
//! revision-signed under the write gate. The in-session `/tasks`
//! checklist is a different object — nothing here touches it.

use serde::Deserialize;
use serde_json::json;

use flyco_core::may::{
    MayReply, MayRunStatus, MaySchedule, MayScheduleChange, MayScheduleDraft, MayScheduleTrigger,
    MayScript, MayWebhook, MayWebhookSignature, MayWorkspaceRequest as Request,
    MayWorkspaceView as View,
};

use super::client::REQUEST_BUDGET;
use super::profiles::{ApiOk, notify_changed};
use super::work::{WorkContext, identity_of};
use super::{MayActions, MayError};

/// `GET /api/sleep` — `origin` stays inside the module: the view and
/// the signature speak only `here`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SleepStatus {
    asleep: bool,
    #[serde(default)]
    origin: Option<String>,
    #[serde(default)]
    reminders: u64,
}

/// One row of `GET /api/tasks` — the trigger arrives as wire JSON and
/// is parsed into the typed union below; the full row, trigger
/// included, feeds the revision so a script or schedule change is a
/// different sheet.
#[derive(Clone, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskRow {
    id: String,
    profile_id: String,
    #[serde(default)]
    session_id: Option<String>,
    name: String,
    trigger: serde_json::Value,
    #[serde(default)]
    script_path: Option<String>,
    #[serde(default)]
    script_inline: Option<String>,
    #[serde(default)]
    needs_network: bool,
    timeout_secs: i64,
    approved: bool,
    enabled: bool,
    #[serde(default)]
    last_run_at: Option<String>,
    #[serde(default)]
    last_run_status: Option<String>,
    #[serde(default)]
    last_run_output: Option<String>,
}

/// The trigger fields the sheet names — token and webhook path stay
/// raw in the row for reveal and the revision, never on a listed task.
struct Trigger {
    draft: MayScheduleTrigger,
    webhook: Option<(String, Option<String>)>,
}

fn trigger_of(raw: &serde_json::Value) -> Result<Trigger, MayError> {
    let invalid = || MayError::Protocol("a scheduled task failed verification".to_owned());
    match raw["kind"].as_str() {
        Some("time") => {
            let draft = match raw["triggerType"].as_str() {
                Some("once") => MayScheduleTrigger::Once {
                    at: raw["runAtUtc"].as_str().ok_or_else(invalid)?.to_owned(),
                },
                Some("cron") => MayScheduleTrigger::Cron {
                    expression: raw["cronUtc"].as_str().ok_or_else(invalid)?.to_owned(),
                },
                _ => return Err(invalid()),
            };
            Ok(Trigger {
                draft,
                webhook: None,
            })
        }
        Some("event") => Ok(Trigger {
            draft: MayScheduleTrigger::Event {
                name: raw["eventName"].as_str().ok_or_else(invalid)?.to_owned(),
            },
            webhook: None,
        }),
        Some("webhook") => {
            let signature = match raw.get("signature") {
                None | Some(serde_json::Value::Null) => None,
                Some(signature) => Some(MayWebhookSignature {
                    secret: signature["secret"].as_str().ok_or_else(invalid)?.to_owned(),
                    header: signature["header"].as_str().ok_or_else(invalid)?.to_owned(),
                }),
            };
            let path = raw["webhookPath"].as_str().ok_or_else(invalid)?.to_owned();
            let public = raw["publicUrl"].as_str().map(ToOwned::to_owned);
            Ok(Trigger {
                draft: MayScheduleTrigger::Webhook { signature },
                webhook: Some((path, public)),
            })
        }
        _ => Err(invalid()),
    }
}

/// The session row re-validated for every action — the profile a
/// schedule belongs to is always the row's, never the request's.
async fn session_profile(ctx: &WorkContext) -> Result<String, MayError> {
    ctx.client
        .get_session(&ctx.session)
        .await?
        .and_then(|row| row.profile_id)
        .ok_or_else(|| MayError::Protocol("the attached session has no profile".to_owned()))
}

async fn sleep_status(ctx: &WorkContext) -> Result<SleepStatus, MayError> {
    ctx.client
        .call("GET", "/api/sleep", None, REQUEST_BUDGET, "read sleep")
        .await
}

fn sleep_view(ctx: &WorkContext, profile: &str, status: &SleepStatus) -> View {
    let here = status.origin.as_deref() == Some(ctx.session.as_str());
    let revision = identity_of(&json!([
        ctx.instance,
        ctx.session,
        profile,
        "sleep",
        status.asleep,
        status.origin,
        status.reminders,
    ]));
    View::Sleep {
        revision,
        asleep: status.asleep,
        here,
        reminders: status.reminders,
    }
}

/// `GET /api/tasks` as raw rows — the revision hashes them verbatim,
/// `updatedAt`, approvals and trigger internals included, so a change
/// the listing does not display is still a different sheet.
async fn task_rows(ctx: &WorkContext) -> Result<Vec<serde_json::Value>, MayError> {
    ctx.client
        .call("GET", "/api/tasks", None, REQUEST_BUDGET, "list schedules")
        .await
}

/// One matched row: raw wire value (revision input) + decoded fields.
struct Matched {
    id: String,
    raw: serde_json::Value,
    row: TaskRow,
}

/// The listing's own rows: profile-filtered, session-owned, unique and
/// safe-segment ids, stably ordered — the opaque target binds each.
fn matched_tasks(
    ctx: &WorkContext,
    profile: &str,
    rows: Vec<serde_json::Value>,
) -> Result<Vec<Matched>, MayError> {
    let invalid = || MayError::Protocol("a scheduled task failed verification".to_owned());
    let mut matched: Vec<Matched> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for raw in rows {
        let row: TaskRow = serde_json::from_value(raw.clone()).map_err(|_| invalid())?;
        if row.profile_id != profile || row.session_id.as_deref() != Some(&ctx.session) {
            continue;
        }
        let safe = !row.id.is_empty()
            && row.id != "."
            && row.id != ".."
            && row
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
        if !safe || !seen.insert(row.id.clone()) {
            return Err(invalid());
        }
        matched.push(Matched {
            id: row.id.clone(),
            raw,
            row,
        });
    }
    matched.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(matched)
}

fn task_view(ctx: &WorkContext, profile: &str, task: &Matched) -> Result<MaySchedule, MayError> {
    let (id, row) = (&task.id, &task.row);
    let script = match (&row.script_inline, &row.script_path) {
        (Some(text), None) => MayScript::Inline { text: text.clone() },
        (None, Some(path)) => MayScript::Path { path: path.clone() },
        _ => {
            return Err(MayError::Protocol(
                "a scheduled task failed verification".to_owned(),
            ));
        }
    };
    let status = row
        .last_run_status
        .as_deref()
        .map(|status| match status {
            "running" => Ok(MayRunStatus::Running),
            "success" => Ok(MayRunStatus::Success),
            "failed" => Ok(MayRunStatus::Failed),
            "interrupted" => Ok(MayRunStatus::Interrupted),
            _ => Err(MayError::Protocol(
                "a scheduled task failed verification".to_owned(),
            )),
        })
        .transpose()?;
    Ok(MaySchedule {
        target: identity_of(&json!(
            [ctx.instance, ctx.session, profile, "schedule", id,]
        )),
        draft: MayScheduleDraft {
            name: row.name.clone(),
            trigger: trigger_of(&row.trigger)?.draft,
            script,
            timeout_secs: u32::try_from(row.timeout_secs).map_err(|_| {
                MayError::Protocol("a scheduled task failed verification".to_owned())
            })?,
            needs_network: row.needs_network,
        },
        enabled: row.enabled,
        approved: row.approved,
        last_run_at: row.last_run_at.clone(),
        last_run_status: status,
        last_run_output: row.last_run_output.clone(),
    })
}

/// The read path: session profile → rows → views + revision over the
/// full matched rows (script, approvals and run status included, on
/// the raw wire value — the token never leaves this function).
/// One verified listing: its revision covers every matched row raw.
struct Listing {
    profile: String,
    matched: Vec<Matched>,
    tasks: Vec<MaySchedule>,
    revision: String,
}

impl Listing {
    /// The opaque target → the matched row — or nothing, which callers
    /// turn into a refusal.
    fn find(&self, ctx: &WorkContext, target: &str) -> Option<&Matched> {
        self.matched.iter().find(|matched| {
            identity_of(&json!([
                ctx.instance,
                ctx.session,
                self.profile,
                "schedule",
                matched.id,
            ])) == *target
        })
    }

    fn view(&self, webhook: Option<MayWebhook>) -> View {
        View::Schedules {
            revision: self.revision.clone(),
            profile: self.profile.clone(),
            tasks: self.tasks.clone(),
            webhook,
        }
    }
}

async fn schedules(ctx: &WorkContext) -> Result<Listing, MayError> {
    let profile = session_profile(ctx).await?;
    let rows = task_rows(ctx).await?;
    let matched = matched_tasks(ctx, &profile, rows)?;
    let revision = identity_of(&json!([
        ctx.instance,
        ctx.session,
        profile,
        "schedules",
        matched.iter().map(|row| &row.raw).collect::<Vec<_>>(),
    ]));
    let mut tasks = Vec::with_capacity(matched.len());
    for row in &matched {
        tasks.push(task_view(ctx, &profile, row)?);
    }
    Ok(Listing {
        profile,
        matched,
        tasks,
        revision,
    })
}

/// `TaskTriggerRequest` for a create — the exact wire kind per draft.
fn trigger_body(trigger: &MayScheduleTrigger) -> serde_json::Value {
    match trigger {
        MayScheduleTrigger::Once { at } => json!({
            "kind": "time", "triggerType": "once", "runAtUtc": at,
        }),
        MayScheduleTrigger::Cron { expression } => json!({
            "kind": "time", "triggerType": "cron", "cronUtc": expression,
        }),
        MayScheduleTrigger::Event { name } => json!({
            "kind": "event", "eventName": name,
        }),
        MayScheduleTrigger::Webhook { signature } => signature.as_ref().map_or_else(
            || json!({"kind": "webhook"}),
            |sig| {
                json!({
                    "kind": "webhook",
                    "signature": { "secret": sig.secret, "header": sig.header },
                })
            },
        ),
    }
}

/// `MayWorkspaceRequest::{Sleep,SetSleep,Schedules,ChangeSchedule,
/// RevealWebhook}` — one typed relay per action.
pub(super) async fn perform(actions: &MayActions, request: &Request) -> Result<MayReply, MayError> {
    let ctx = &actions.work();
    match request {
        Request::Sleep => {
            let profile = session_profile(ctx).await?;
            let status = sleep_status(ctx).await?;
            Ok(MayReply::Workspace {
                view: sleep_view(ctx, &profile, &status),
            })
        }
        Request::SetSleep { revision, asleep } => set_sleep(ctx, revision, *asleep).await,
        Request::Schedules => Ok(MayReply::Workspace {
            view: schedules(ctx).await?.view(None),
        }),
        Request::ChangeSchedule { revision, change } => {
            change_schedule(ctx, revision, change).await
        }
        Request::RevealWebhook { revision, target } => reveal(ctx, revision, target).await,
        _ => unreachable!("automation dispatch covers only sleep and schedules"),
    }
}

/// `SetSleep` — the gate spans the whole POST + readback. Only a reply
/// showing THIS session's direction counts: sleeping from here means
/// `origin == session`, waking means `asleep == false`.
async fn set_sleep(ctx: &WorkContext, revision: &str, asleep: bool) -> Result<MayReply, MayError> {
    let _gate = ctx.write_gate.lock().await;
    let profile = session_profile(ctx).await?;
    let before = sleep_status(ctx).await?;
    if let View::Sleep {
        revision: current, ..
    } = sleep_view(ctx, &profile, &before)
        && current != *revision
    {
        return Ok(MayReply::refused("Sleep state changed. Reload to review."));
    }
    if before.asleep == asleep {
        return Ok(MayReply::refused("The daemon is already in that state."));
    }
    let status: SleepStatus = if asleep {
        ctx.client
            .call(
                "POST",
                "/api/sleep",
                Some(json!({"sessionId": ctx.session}).to_string().into()),
                REQUEST_BUDGET,
                "start sleep",
            )
            .await?
    } else {
        ctx.client
            .call("DELETE", "/api/sleep", None, REQUEST_BUDGET, "end sleep")
            .await?
    };
    // The POST reply AND the readback must carry this session's
    // direction — sleeping owned elsewhere is never treated as ours.
    let mine = |status: &SleepStatus| {
        status.asleep == asleep && (!asleep || status.origin.as_deref() == Some(&ctx.session))
    };
    if !mine(&status) {
        return Ok(MayReply::refused(
            "Sleep did not read back as set. Reload to check.",
        ));
    }
    notify_changed(ctx).await?;
    let after = sleep_status(ctx).await?;
    if !mine(&after) {
        return Ok(MayReply::refused(
            "Sleep did not read back as set. Reload to check.",
        ));
    }
    Ok(MayReply::Workspace {
        view: sleep_view(ctx, &profile, &after),
    })
}

/// Blank names, blank scripts, blank times and zero timeouts never
/// reach the wire — validate before any mutation.
fn checked_draft(draft: &MayScheduleDraft) -> Option<MayReply> {
    if draft.name.trim().is_empty() {
        return Some(MayReply::refused("A task needs a name."));
    }
    let script_blank = match &draft.script {
        MayScript::Inline { text } => text.trim().is_empty(),
        MayScript::Path { path } => path.trim().is_empty(),
    };
    if script_blank {
        return Some(MayReply::refused("A task needs a script."));
    }
    if draft.timeout_secs == 0 {
        return Some(MayReply::refused("A task needs a timeout."));
    }
    let time_blank = match &draft.trigger {
        MayScheduleTrigger::Once { at } => at.trim().is_empty(),
        MayScheduleTrigger::Cron { expression } => expression.trim().is_empty(),
        MayScheduleTrigger::Event { name } => name.trim().is_empty(),
        MayScheduleTrigger::Webhook { .. } => false,
    };
    if time_blank {
        return Some(MayReply::refused("The trigger needs a value."));
    }
    None
}

/// `ChangeSchedule` — revision-bound mutation + authoritative readback.
async fn change_schedule(
    ctx: &WorkContext,
    revision: &str,
    change: &MayScheduleChange,
) -> Result<MayReply, MayError> {
    let _gate = ctx.write_gate.lock().await;
    let before = schedules(ctx).await?;
    if before.revision != *revision {
        return Ok(MayReply::refused(
            "Schedules changed. Reload before applying.",
        ));
    }
    // A create/edit answers with the acknowledged row — the readback
    // compares the fresh listing against it field by field.
    let ack: Option<TaskRow> = match change {
        MayScheduleChange::Create { draft } => match create(ctx, &before, draft).await? {
            Ok(row) => Some(row),
            Err(reply) => return Ok(reply),
        },
        MayScheduleChange::Edit {
            target,
            name,
            script,
            timeout_secs,
            time,
        } => match edit(
            ctx,
            &before,
            target,
            name,
            script,
            *timeout_secs,
            time.as_deref(),
        )
        .await?
        {
            Ok(row) => Some(row),
            Err(reply) => return Ok(reply),
        },
        _ => {
            let reply = match change {
                MayScheduleChange::Enable { target, enabled } => {
                    toggle(ctx, &before, target, *enabled).await?
                }
                MayScheduleChange::Approve { target } => approve(ctx, &before, target).await?,
                MayScheduleChange::Run { target } => run(ctx, &before, target).await?,
                MayScheduleChange::Remove { target } => remove(ctx, &before, target).await?,
                _ => unreachable!(),
            };
            if let Some(reply) = reply {
                return Ok(reply);
            }
            None
        }
    };
    notify_changed(ctx).await?;
    let after = schedules(ctx).await?;
    // The readback is the authority: the mutation's effect must be
    // visible on the fresh listing, not assumed.
    let confirmed = match (change, &ack) {
        (MayScheduleChange::Create { .. } | MayScheduleChange::Edit { .. }, Some(ack)) => {
            after.profile == before.profile
                && after.matched.iter().any(|m| {
                    m.id == ack.id
                        && m.row.trigger == ack.trigger
                        && m.row.name == ack.name
                        && m.row.script_path == ack.script_path
                        && m.row.script_inline == ack.script_inline
                        && m.row.timeout_secs == ack.timeout_secs
                        && m.row.needs_network == ack.needs_network
                        && m.row.approved == ack.approved
                        && m.row.enabled == ack.enabled
                })
        }
        (MayScheduleChange::Run { target }, _) => after.find(ctx, target).is_some(),
        (MayScheduleChange::Enable { target, enabled }, _) => after
            .find(ctx, target)
            .is_some_and(|row| row.row.enabled == *enabled),
        (MayScheduleChange::Approve { target }, _) => {
            after.find(ctx, target).is_some_and(|row| row.row.approved)
        }
        (MayScheduleChange::Remove { target }, _) => after.find(ctx, target).is_none(),
        _ => false,
    };
    if !confirmed {
        return Ok(MayReply::refused(
            "The change did not read back. Reload to check.",
        ));
    }
    Ok(MayReply::Workspace {
        view: after.view(None),
    })
}

/// `RevealWebhook` — the only reply carrying the webhook address,
/// bound to the listed target on the signed revision.
async fn reveal(ctx: &WorkContext, revision: &str, target: &str) -> Result<MayReply, MayError> {
    let listing = schedules(ctx).await?;
    if listing.revision != *revision {
        return Ok(MayReply::refused(
            "Schedules changed. Reload before revealing.",
        ));
    }
    let Some(matched) = listing.find(ctx, target) else {
        return Ok(MayReply::refused("The task is no longer listed."));
    };
    let Some((path, public)) = trigger_of(&matched.row.trigger)?.webhook else {
        return Ok(MayReply::refused("That task has no webhook."));
    };
    Ok(MayReply::Workspace {
        view: listing.view(Some(MayWebhook {
            target: target.to_owned(),
            path,
            public_url: public,
        })),
    })
}

/// `POST /api/tasks` — the reply must be a NEW row for this
/// session/profile carrying exactly the persisted draft.
async fn create(
    ctx: &WorkContext,
    listing: &Listing,
    draft: &MayScheduleDraft,
) -> Result<Result<TaskRow, MayReply>, MayError> {
    if let Some(reply) = checked_draft(draft) {
        return Ok(Err(reply));
    }
    let (script_inline, script_path) = match &draft.script {
        MayScript::Inline { text } => (Some(text.as_str()), None),
        MayScript::Path { path } => (None, Some(path.as_str())),
    };
    let created: TaskRow = ctx
        .client
        .call(
            "POST",
            "/api/tasks",
            Some(
                json!({
                    "profileId": listing.profile,
                    "sessionId": ctx.session,
                    "name": draft.name,
                    "trigger": trigger_body(&draft.trigger),
                    "scriptInline": script_inline,
                    "scriptPath": script_path,
                    "needsNetwork": draft.needs_network,
                    "timeoutSecs": draft.timeout_secs,
                })
                .to_string()
                .into(),
            ),
            REQUEST_BUDGET,
            "create schedule",
        )
        .await?;
    if created.approved
        || created.profile_id != listing.profile
        || created.session_id.as_deref() != Some(&ctx.session)
        || listing.matched.iter().any(|row| row.id == created.id)
    {
        return Err(MayError::Protocol(
            "the created task answered a different session".to_owned(),
        ));
    }
    // May canonicalizes times; the ack's own values are the authority
    // — the draft binds only the typed variant, an event's name and a
    // signature's secret + lowercased header.
    let persisted = trigger_of(&created.trigger)?.draft;
    let trigger_ok = match (&persisted, &draft.trigger) {
        (MayScheduleTrigger::Once { .. }, MayScheduleTrigger::Once { .. })
        | (MayScheduleTrigger::Cron { .. }, MayScheduleTrigger::Cron { .. }) => true,
        (MayScheduleTrigger::Event { name: stored }, MayScheduleTrigger::Event { name }) => {
            *stored == name.trim().to_lowercase()
        }
        (
            MayScheduleTrigger::Webhook {
                signature: stored_sig,
            },
            MayScheduleTrigger::Webhook { signature },
        ) => match (stored_sig, signature) {
            (None, None) => true,
            (Some(stored), Some(sig)) => {
                stored.secret == sig.secret.trim()
                    && stored.header == sig.header.trim().to_lowercase()
            }
            _ => false,
        },
        _ => false,
    };
    let script_ok = match &draft.script {
        MayScript::Inline { text } => {
            created.script_inline.as_deref() == Some(text.trim()) && created.script_path.is_none()
        }
        MayScript::Path { path } => {
            created.script_path.as_deref() == Some(path.trim()) && created.script_inline.is_none()
        }
    };
    if created.name != draft.name
        || created.timeout_secs != i64::from(draft.timeout_secs)
        || created.needs_network != draft.needs_network
        || !script_ok
        || !trigger_ok
    {
        return Err(MayError::Protocol(
            "the created task did not persist the draft".to_owned(),
        ));
    }
    Ok(Ok(created))
}

/// `PUT /api/tasks/{id}` — script kind and trigger kind are fixed;
/// only name, script body, timeout and the existing trigger's own
/// time field move. Approval is retained natively.
async fn edit(
    ctx: &WorkContext,
    listing: &Listing,
    target: &str,
    name: &str,
    script: &MayScript,
    timeout_secs: u32,
    time: Option<&str>,
) -> Result<Result<TaskRow, MayReply>, MayError> {
    if name.trim().is_empty()
        || timeout_secs == 0
        || time.is_some_and(|at| at.trim().is_empty())
        || match script {
            MayScript::Inline { text } => text.trim().is_empty(),
            MayScript::Path { path } => path.trim().is_empty(),
        }
    {
        return Ok(Err(MayReply::refused(
            "A task needs a name, script and timeout.",
        )));
    }
    let Some(matched) = listing.find(ctx, target) else {
        return Ok(Err(MayReply::refused("The task is no longer listed.")));
    };
    let id = matched.id.clone();
    let row = &matched.row;
    // The script kind is fixed: inline stays inline, path stays path.
    let (inline, path) = match (script, &row.script_inline, &row.script_path) {
        (MayScript::Inline { text }, Some(_), None) => (Some(text.as_str()), None),
        (MayScript::Path { path }, None, Some(_)) => (None, Some(path.as_str())),
        _ => {
            return Ok(Err(MayReply::refused(
                "The script kind cannot change in an edit.",
            )));
        }
    };
    let trigger = trigger_of(&row.trigger)?;
    let mut body = json!({
        "name": name,
        "timeoutSecs": timeout_secs,
        "scriptInline": inline,
        "scriptPath": path,
    });
    match (&trigger.draft, time) {
        (MayScheduleTrigger::Once { .. }, Some(at)) => body["runAt"] = json!(at),
        (MayScheduleTrigger::Cron { .. }, Some(expression)) => {
            body["cronExpression"] = json!(expression);
        }
        (MayScheduleTrigger::Event { .. } | MayScheduleTrigger::Webhook { .. }, Some(_)) => {
            return Ok(Err(MayReply::refused(
                "Only a time trigger takes a new run time.",
            )));
        }
        (_, None) => {}
    }
    let updated: TaskRow = ctx
        .client
        .call(
            "PUT",
            &format!("/api/tasks/{id}"),
            Some(body.to_string().into()),
            REQUEST_BUDGET,
            "edit schedule",
        )
        .await?;
    if updated.id != id
        || updated.profile_id != listing.profile
        || updated.session_id.as_deref() != Some(&ctx.session)
    {
        return Err(MayError::Protocol(
            "the edited task answered a different row".to_owned(),
        ));
    }
    // The ack must be the same row with the requested fields moved:
    // the trigger decodes to exactly the persisted draft May's PUT
    // produces — `time` trimmed, everything else unchanged.
    let expected_trigger = match (trigger.draft, time.map(str::trim)) {
        (MayScheduleTrigger::Once { .. }, Some(at)) => {
            MayScheduleTrigger::Once { at: at.to_owned() }
        }
        (MayScheduleTrigger::Cron { .. }, Some(expression)) => MayScheduleTrigger::Cron {
            expression: expression.to_owned(),
        },
        (other, _) => other,
    };
    if updated.name != name
        || updated.script_inline.as_deref() != inline.map(str::trim)
        || updated.script_path.as_deref() != path.map(str::trim)
        || updated.timeout_secs != i64::from(timeout_secs)
        || updated.approved != row.approved
        || updated.enabled != row.enabled
        || updated.needs_network != row.needs_network
        || trigger_of(&updated.trigger)?.draft != expected_trigger
    {
        return Ok(Err(MayReply::refused(
            "The change did not read back. Reload to check.",
        )));
    }
    Ok(Ok(updated))
}

/// `PUT {enabled}` — the row must answer back with the flag set.
async fn toggle(
    ctx: &WorkContext,
    listing: &Listing,
    target: &str,
    enabled: bool,
) -> Result<Option<MayReply>, MayError> {
    let Some(matched) = listing.find(ctx, target) else {
        return Ok(Some(MayReply::refused("The task is no longer listed.")));
    };
    let id = matched.id.clone();
    let updated: TaskRow = ctx
        .client
        .call(
            "PUT",
            &format!("/api/tasks/{id}"),
            Some(json!({"enabled": enabled}).to_string().into()),
            REQUEST_BUDGET,
            "toggle schedule",
        )
        .await?;
    if updated.id != id
        || updated.profile_id != listing.profile
        || updated.session_id.as_deref() != Some(&ctx.session)
    {
        return Err(MayError::Protocol(
            "the toggled task answered a different row".to_owned(),
        ));
    }
    if updated.enabled != enabled {
        return Ok(Some(MayReply::refused(
            "The change did not read back. Reload to check.",
        )));
    }
    Ok(None)
}

/// `POST {id}/approve` — approves exactly the listed script.
async fn approve(
    ctx: &WorkContext,
    listing: &Listing,
    target: &str,
) -> Result<Option<MayReply>, MayError> {
    let Some(matched) = listing.find(ctx, target) else {
        return Ok(Some(MayReply::refused("The task is no longer listed.")));
    };
    let ack: ApiOk = ctx
        .client
        .call(
            "POST",
            &format!("/api/tasks/{}/approve", matched.id),
            None,
            REQUEST_BUDGET,
            "approve schedule",
        )
        .await?;
    if !ack.ok {
        return Ok(Some(MayReply::refused("May refused the approval.")));
    }
    Ok(None)
}

/// `POST {id}/run` — manual runs require an approved row.
async fn run(
    ctx: &WorkContext,
    listing: &Listing,
    target: &str,
) -> Result<Option<MayReply>, MayError> {
    let Some(matched) = listing.find(ctx, target) else {
        return Ok(Some(MayReply::refused("The task is no longer listed.")));
    };
    if !matched.row.approved {
        return Ok(Some(MayReply::refused(
            "Approve the task's script before running it.",
        )));
    }
    let ack: serde_json::Value = ctx
        .client
        .call(
            "POST",
            &format!("/api/tasks/{}/run", matched.id),
            None,
            REQUEST_BUDGET,
            "run schedule",
        )
        .await?;
    if ack["ok"] != serde_json::json!(true) || ack["triggered"] != serde_json::json!(1) {
        return Err(MayError::Protocol(
            "the run acknowledgement did not confirm".to_owned(),
        ));
    }
    Ok(None)
}

/// `DELETE {id}` — the readback confirms the row is gone.
async fn remove(
    ctx: &WorkContext,
    listing: &Listing,
    target: &str,
) -> Result<Option<MayReply>, MayError> {
    let Some(matched) = listing.find(ctx, target) else {
        return Ok(Some(MayReply::refused("The task is no longer listed.")));
    };
    let ack: ApiOk = ctx
        .client
        .call(
            "DELETE",
            &format!("/api/tasks/{}", matched.id),
            None,
            REQUEST_BUDGET,
            "remove schedule",
        )
        .await?;
    if !ack.ok {
        return Ok(Some(MayReply::refused("May refused the deletion.")));
    }
    Ok(None)
}
