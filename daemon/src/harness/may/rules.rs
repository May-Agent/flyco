//! The rules-import sheet: `POST /api/flyco/rules` on the session's own
//! May daemon. Every request re-reads the native sheet — preview first,
//! `start` only off the exact snapshot — and every mutation is bound to
//! the public revision, never to a guessed native one.

use flyco_core::may::{
    MayReply, MayRules, MayRulesApproval, MayRulesSource, MayRulesState,
    MayWorkspaceRequest as Request, MayWorkspaceView as View,
};
use serde_json::json;

use super::client::REQUEST_BUDGET;
use super::events::RuntimeSnapshot;
use super::work::{identity_of, to_question_set, waits};
use super::{MayActions, MayError, profiles::profile_rows};

/// The native `/api/flyco/rules` reply — names and flags only.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
struct NativeSheet {
    revision: String,
    has_rules: bool,
    has_global: bool,
    skills: Vec<String>,
    skipped: Vec<String>,
    imported: Vec<String>,
    child: Option<String>,
    active: bool,
}

/// The attached session's verified binding — what the native adapter
/// validates the import against.
pub(super) struct Parent {
    pub(super) profile: String,
    pub(super) model: String,
    pub(super) effort: Option<String>,
}

/// This source's dedicated child — one snapshot verified once, reused
/// for the questions embed, the decision and the stop. The child's own
/// model/effort stay attached so a past import displays what it ran
/// with — never fabricated from the parent.
struct Child {
    id: String,
    model: String,
    effort: Option<String>,
    runtime: RuntimeSnapshot,
}

/// The prelude every mutation shares: re-read the native sheet and
/// compare the client-bound revision — the caller holds `write_gate`
/// for the whole read+write+readback. `None` answers the stale
/// refusal; `Some` carries the verified parts through.
async fn checked(
    actions: &MayActions,
    source: MayRulesSource,
    revision: &str,
) -> Result<Option<Parts>, MayError> {
    let parts = native_parts(actions, source, None).await?;
    if public_sheet(actions, source, &parts).revision != revision {
        return Ok(None);
    }
    Ok(Some(parts))
}

/// `MayWorkspaceRequest::Rules*` — the one typed relay per action. The
/// write gate spans the whole action — preview re-read, mutation, the
/// re-read the reply carries — so two actions can never interleave
/// one native snapshot into another's write.
pub(super) async fn perform(actions: &MayActions, request: &Request) -> Result<MayReply, MayError> {
    let _gate = actions.write_gate.lock().await;
    match request {
        Request::Rules { source } => read(actions, *source, None).await,
        Request::ImportRules { source, revision } => {
            let Some(parts) = checked(actions, *source, revision).await? else {
                return Ok(MayReply::refused("Rules import changed. Reload to review."));
            };
            if parts.sheet.active {
                return Ok(MayReply::refused("A rules import is already running."));
            }
            // Nothing reviewable to copy — no rules file and no skill
            // the profile lacks — is never a start.
            let copyable = parts
                .sheet
                .skills
                .iter()
                .any(|name| !parts.sheet.skipped.contains(name));
            if !parts.sheet.has_rules && !copyable {
                return Ok(MayReply::refused("There is nothing to import."));
            }
            read(actions, *source, Some(parts.sheet.revision.as_str())).await
        }
        Request::AnswerRules {
            source,
            revision,
            request: target,
            answers,
        } => {
            let Some(parts) = checked(actions, *source, revision).await? else {
                return Ok(MayReply::refused("Rules import changed. Reload to review."));
            };
            let Some(child) = &parts.child else {
                return Ok(MayReply::refused("No import session is open."));
            };
            let mut ctx = actions.work();
            ctx.session.clone_from(&child.id);
            super::work::answer_questions_locked(&ctx, target, answers).await?;
            read(actions, *source, None).await
        }
        Request::DecideRules {
            source,
            revision,
            approved,
        } => {
            let Some(parts) = checked(actions, *source, revision).await? else {
                return Ok(MayReply::refused("Rules import changed. Reload to review."));
            };
            let Some(child) = &parts.child else {
                return Ok(MayReply::refused("No import session is waiting."));
            };
            // The decision answers the CURRENT blocking id — nothing
            // remembered, nothing of the parent's.
            let (native_id, kind) = if let Some(wait) = &child.runtime.waiting_permission {
                (wait.id.clone(), "permission")
            } else if let Some(wait) = &child.runtime.waiting_workspace {
                (wait.id.clone(), "workspace")
            } else {
                return Ok(MayReply::refused(
                    "The import session is not waiting on a decision.",
                ));
            };
            if native_id.is_empty() || native_id == "." || native_id == ".." {
                return Err(MayError::Protocol(
                    "the wait's interaction id is malformed".to_owned(),
                ));
            }
            let encoded: String =
                url::form_urlencoded::byte_serialize(native_id.as_bytes()).collect();
            actions
                .client
                .respond_interaction(&encoded, &json!({"kind": kind, "approved": approved}))
                .await?;
            read(actions, *source, None).await
        }
        Request::StopRules { source, revision } => {
            let Some(parts) = checked(actions, *source, revision).await? else {
                return Ok(MayReply::refused("Rules import changed. Reload to review."));
            };
            let public = public_sheet(actions, *source, &parts);
            // Only a live child may be stopped — an idle one's row is
            // the report, not a target.
            let Some(child) = &parts.child else {
                return Ok(MayReply::refused("The import session is unavailable."));
            };
            if !matches!(
                public.state,
                MayRulesState::Running | MayRulesState::Waiting
            ) {
                return Ok(MayReply::refused("The import session is not running."));
            }
            actions.client.interrupt(&child.id).await?;
            read(actions, *source, None).await
        }
        _ => Err(MayError::Unsupported("not a rules request")),
    }
}

/// The attached session — live, on a local profile, catalog-bound.
pub(super) async fn attached_parent(actions: &MayActions) -> Result<Parent, MayError> {
    let row = actions
        .client
        .get_session(&actions.session)
        .await?
        .ok_or_else(|| MayError::Protocol("the attached session is unavailable".to_owned()))?;
    let profile = row
        .profile_id
        .clone()
        .ok_or_else(|| MayError::Protocol("the attached session has no profile".to_owned()))?;
    let rows = profile_rows(&actions.client).await?;
    let listed = rows
        .iter()
        .find(|entry| entry.id == profile)
        .ok_or_else(|| MayError::Protocol("the session's profile is not listed".to_owned()))?;
    if !matches!(
        listed.environment,
        flyco_core::may::MayProfileEnvironment::Local
    ) {
        return Err(MayError::Protocol(
            "the session's profile is not local".to_owned(),
        ));
    }
    flyco_core::may::check_may_companion(
        &actions.models,
        &row.model,
        row.reasoning_effort.as_deref(),
    )
    .map_err(|_| MayError::Protocol("the session's model is not a catalog companion".to_owned()))?;
    Ok(Parent {
        profile,
        model: row.model,
        effort: row.reasoning_effort,
    })
}

/// A child id must be a single safe path segment, never the parent.
pub(super) fn safe_segment(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The child the sheet names, verified against the parent — exact
/// model and effort, same profile, catalog-bound, never yolo. An
/// unverifiable child fails closed rather than reading as idle.
async fn verified_child(
    actions: &MayActions,
    parent: &Parent,
    id: &str,
) -> Result<Child, MayError> {
    let invalid = || MayError::Protocol("the import session failed verification".to_owned());
    if !safe_segment(id) || id == actions.session {
        return Err(invalid());
    }
    let row = actions.client.get_session(id).await?.ok_or_else(invalid)?;
    if row.profile_id.as_deref() != Some(parent.profile.as_str())
        || row.runtime.as_ref().is_none_or(|runtime| runtime.yolo)
    {
        return Err(invalid());
    }
    flyco_core::may::check_may_companion(
        &actions.models,
        &row.model,
        row.reasoning_effort.as_deref(),
    )
    .map_err(|_| invalid())?;
    let runtime = row.runtime.ok_or_else(invalid)?;
    Ok(Child {
        id: id.to_owned(),
        model: row.model,
        effort: row.reasoning_effort,
        runtime,
    })
}

/// The full snapshot one action needs: native sheet + verified parent +
/// this source's verified child.
struct Parts {
    sheet: NativeSheet,
    parent: Parent,
    child: Option<Child>,
}

/// One POST to `/api/flyco/rules` — `start` is `None` on every read;
/// the second call's `Some(native revision)` is the only write.
async fn native_parts(
    actions: &MayActions,
    source: MayRulesSource,
    start: Option<&str>,
) -> Result<Parts, MayError> {
    let parent = attached_parent(actions).await?;
    let label = match source {
        MayRulesSource::Claude => "claude",
        MayRulesSource::Codex => "codex",
    };
    let body = json!({
        "parent": actions.session,
        "profile": parent.profile,
        "model": parent.model,
        "effort": parent.effort,
        "source": label,
        "start": start,
    });
    let sheet: NativeSheet = actions
        .client
        .call(
            "POST",
            "/api/flyco/rules",
            Some(body.to_string().into()),
            REQUEST_BUDGET,
            "rules import sheet",
        )
        .await?;
    let child = match &sheet.child {
        Some(id) => Some(verified_child(actions, &parent, id).await?),
        None => None,
    };
    // A start that carries rules must return a child bound to THIS
    // parent's exact model and effort — anything else is a drift, not
    // an import.
    if start.is_some() && sheet.has_rules {
        let Some(child) = &child else {
            return Err(MayError::Protocol(
                "the rules import opened no session".to_owned(),
            ));
        };
        if child.model != parent.model || child.effort != parent.effort {
            return Err(MayError::Protocol(
                "the import session does not match the parent".to_owned(),
            ));
        }
    }
    Ok(Parts {
        sheet,
        parent,
        child,
    })
}

/// The wait kind and detail as the public approval.
fn approval_of(runtime: &RuntimeSnapshot) -> Option<MayRulesApproval> {
    if let Some(wait) = &runtime.waiting_permission {
        let mut detail = wait.script.clone();
        if !wait.mode.is_empty() {
            detail = format!("{} {}", wait.mode, detail);
        }
        if let Some(interpreter) = &wait.interpreter {
            detail = format!("{detail} [{interpreter}]");
        }
        return Some(MayRulesApproval {
            kind: "permission".to_owned(),
            detail,
            reason: wait.description.clone().unwrap_or_default(),
        });
    }
    runtime
        .waiting_workspace
        .as_ref()
        .map(|wait| MayRulesApproval {
            kind: "workspace".to_owned(),
            detail: wait.path.clone(),
            reason: wait.reason.clone(),
        })
}

/// Native snapshot + child runtime → the public sheet.
fn public_sheet(actions: &MayActions, source: MayRulesSource, parts: &Parts) -> MayRules {
    let (state, questions, approval) = match &parts.child {
        Some(child) => {
            let mut ctx = actions.work();
            ctx.session.clone_from(&child.id);
            let questions = waits(&child.runtime)
                .map(|(wait, blocking)| to_question_set(&ctx, wait, blocking))
                .collect::<Vec<_>>();
            let state = if !child.runtime.open_questions.is_empty()
                || child.runtime.waiting_permission.is_some()
                || child.runtime.waiting_workspace.is_some()
                || child.runtime.waiting_ask_user.is_some()
            {
                MayRulesState::Waiting
            } else {
                match child.runtime.state.as_str() {
                    "running" | "starting" => MayRulesState::Running,
                    // The sheet is busy but this source's child is done
                    // — the OTHER agent's import owns the busy flag.
                    _ if parts.sheet.active => MayRulesState::OtherActive,
                    _ => MayRulesState::Idle,
                }
            };
            (state, questions, approval_of(&child.runtime))
        }
        None if parts.sheet.active => (MayRulesState::OtherActive, Vec::new(), None),
        None => (MayRulesState::Ready, Vec::new(), None),
    };
    let permission_id = parts
        .child
        .as_ref()
        .and_then(|c| c.runtime.waiting_permission.as_ref().map(|w| w.id.clone()));
    let workspace_id = parts
        .child
        .as_ref()
        .and_then(|c| c.runtime.waiting_workspace.as_ref().map(|w| w.id.clone()));
    // Only a LIVE child owns the displayed model/effort — an idle one
    // is history, and the next import starts on the parent's current
    // selection. The hash carries whichever pair is displayed.
    let active_child = parts
        .child
        .as_ref()
        .filter(|_| matches!(state, MayRulesState::Waiting | MayRulesState::Running));
    let (model, effort) = active_child.map_or((&parts.parent.model, &parts.parent.effort), |c| {
        (&c.model, &c.effort)
    });
    let revision = identity_of(&json!([
        actions.instance,
        actions.session,
        match source {
            MayRulesSource::Claude => "claude",
            MayRulesSource::Codex => "codex",
        },
        parts.parent.profile,
        model,
        effort,
        parts.sheet.revision,
        parts.sheet.child,
        state,
        questions,
        permission_id,
        workspace_id,
        approval,
    ]));
    MayRules {
        source,
        profile: parts.parent.profile.clone(),
        model: model.clone(),
        effort: effort.clone(),
        revision,
        has_rules: parts.sheet.has_rules,
        has_global: parts.sheet.has_global,
        skills: parts.sheet.skills.clone(),
        skipped: parts.sheet.skipped.clone(),
        imported: parts.sheet.imported.clone(),
        state,
        questions,
        approval,
    }
}

/// Read → public view reply.
async fn read(
    actions: &MayActions,
    source: MayRulesSource,
    start: Option<&str>,
) -> Result<MayReply, MayError> {
    let parts = native_parts(actions, source, start).await?;
    let rules = public_sheet(actions, source, &parts);
    Ok(MayReply::Workspace {
        view: View::Rules {
            rules: Box::new(rules),
        },
    })
}
