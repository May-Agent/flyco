//! `POST /api/flyco/rules` — the rules import the flyco companion
//! drives. One handler serves the preview (`start: null`) and the
//! confirmed start (`start: <revision>`), so every write names the
//! snapshot it was reviewed from and every read is free.
//!
//! The copy always comes from the agent's own canonical home
//! (`~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `…/skills`) resolved
//! through [`ForeignAgent`]: a request can neither name a path nor
//! smuggle one through a linked root — linked trees refuse, and the
//! destination's skill directory must resolve inside `.may`. Nothing
//! the route returns carries a native path, file content or a raw io
//! error; a refusal names only `destination changed` or `running`.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use skyzen::utils::{Json, State};
use skyzen::{Error as SkyError, Result as SkyResult, ToSchema};

use crate::config::MayConfig;
use crate::db::ChatDb;
use crate::db::entity::session_companions::Model as CompanionLink;
use crate::error::{bad_request_error, internal_error_message};
use crate::rules_import::{RulesImport, copy_skills};
use crate::session::MayHomePaths;
use crate::session::import::ForeignAgent;
use crate::skill::SkillManager;
use crate::state::DaemonState;
use crate::types::ChatRequest;
use crate::ui_event_bus::UiEventTopics;
use may_protocol::session_runtime::SessionRuntimeState;
use serde::{Deserialize, Serialize};
use sha2::Digest;

/// One request — preview when `start` is null, the confirmed start
/// when it names the previewed sheet's revision.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    /// The flyco parent session.
    pub(crate) parent: String,
    /// The parent session's profile id.
    pub(crate) profile: String,
    /// The parent session's model — `flyco::<id>` and matching.
    pub(crate) model: String,
    /// The parent session's reasoning-effort override.
    #[serde(default)]
    pub(crate) effort: Option<String>,
    /// `claude` or `codex`.
    pub(crate) source: String,
    /// The previewed sheet's revision — `null` asks for the preview.
    #[serde(default)]
    pub(crate) start: Option<String>,
}

/// The names-only sheet both sides sign — the opaque revision binds the
/// snapshot; the reports are ordered name lists, never paths.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) struct Sheet {
    /// What the confirmed start must name — native snapshot + binding.
    pub(crate) revision: String,
    /// Whether the agent's global rules file exists.
    pub(crate) has_rules: bool,
    /// Whether May's profile-level `AGENTS.md` already exists.
    pub(crate) has_global: bool,
    /// The source's skill names, sorted.
    pub(crate) skills: Vec<String>,
    /// Names skipped because the profile's skill directory already
    /// holds them.
    pub(crate) skipped: Vec<String>,
    /// Names the confirmed start copied (empty on a preview).
    pub(crate) imported: Vec<String>,
    /// The running or last import session, when one is recorded.
    pub(crate) child: Option<String>,
    /// Whether an import session — either source — is live.
    pub(crate) active: bool,
}

/// The read side of a sheet — the db, May's home and the user's home.
/// `Store` keeps previews and skills-only starts free of the daemon's
/// session/tool machinery; a rules import opens sessions through
/// `DaemonState` alone.
struct Store<'a> {
    db: &'a ChatDb,
    may_dir: &'a Path,
    home: &'a Path,
}

/// A source's canonical paths, resolved locally — never the request's.
struct Source {
    rules_file: PathBuf,
    skills_dir: PathBuf,
    role: String,
}

/// The companion role a source's import child carries.
const fn role_of(agent: ForeignAgent) -> &'static str {
    match agent {
        ForeignAgent::Claude => "flyco-rules-claude",
        ForeignAgent::Codex => "flyco-rules-codex",
    }
}

/// The linked-root check: NO component from `root` to `path` —
/// `root` itself included, since a linked `.may` root swaps the whole
/// destination — may be a symlink. Only ever called off the async
/// executor (`scan` runs inside `blocking::unblock`).
fn check_linked(path: &Path, root: &Path) -> Result<(), SkyError> {
    let mut cursor = path;
    loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(meta) if meta.is_symlink() => {
                return Err(bad_request_error("destination changed"));
            }
            Ok(_) => {}
            // A missing component still walks on — the anchor may be
            // linked even where `path` itself does not exist.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => {
                return Err(internal_error_message("destination changed"));
            }
        }
        if cursor == root {
            break;
        }
        cursor = cursor
            .parent()
            .ok_or_else(|| bad_request_error("destination changed"))?;
    }
    Ok(())
}

/// Length-delimited names and paths in the revision hash — a name can
/// never collide into the next segment's bytes.
fn feed_name(hash: &mut sha2::Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

/// One file's presence tag, length and bytes into the revision hash —
/// read only after `symlink_metadata` proves it a regular, single-linked
/// file (a FIFO, symlink or hardlink refuses before any open).
fn feed_file(hash: &mut sha2::Sha256, path: &Path) -> Result<bool, SkyError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            hash.update([0u8]);
            return Ok(false);
        }
        Err(_) => {
            return Err(internal_error_message("destination changed"));
        }
    };
    if meta.is_symlink() || !meta.is_file() {
        return Err(bad_request_error("destination changed"));
    }
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
        return Err(bad_request_error("destination changed"));
    }
    hash.update([1u8]);
    let mut file =
        std::fs::File::open(path).map_err(|_| internal_error_message("destination changed"))?;
    let size = meta.len();
    hash.update(size.to_le_bytes());
    let mut remaining = size;
    let mut buffer = vec![0u8; 8192.min(size.max(1) as usize)];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        let read = std::io::Read::read(&mut file, &mut buffer[..take])
            .map_err(|_| internal_error_message("destination changed"))?;
        if read == 0 {
            return Err(internal_error_message("destination changed"));
        }
        hash.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(true)
}

/// Direct entry names present at `root` — occupancy per
/// `register_from_local_path`: ANY entry claims its name, a file as
/// much as a directory. Linked or non-UTF-8 entries refuse.
fn occupied_dirs(root: &Path) -> Result<Vec<String>, SkyError> {
    let mut names = Vec::new();
    match std::fs::read_dir(root) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|_| internal_error_message("destination changed"))?;
                if std::fs::symlink_metadata(entry.path())
                    .map_err(|_| internal_error_message("destination changed"))?
                    .is_symlink()
                {
                    return Err(bad_request_error("destination changed"));
                }
                names.push(
                    entry
                        .file_name()
                        .into_string()
                        .map_err(|_| bad_request_error("destination changed"))?,
                );
            }
            names.sort();
            Ok(names)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(internal_error_message("destination changed")),
    }
}

/// Sorted `SKILL.md` skill directory names — the source listing. A
/// linked first-level entry or non-regular `SKILL.md` refuses; an
/// unreadable directory is an error, not an empty preview.
fn skill_dirs(root: &Path) -> Result<Vec<String>, SkyError> {
    let mut names = Vec::new();
    match std::fs::read_dir(root) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|_| internal_error_message("destination changed"))?;
                if std::fs::symlink_metadata(entry.path())
                    .map_err(|_| internal_error_message("destination changed"))?
                    .is_symlink()
                {
                    return Err(bad_request_error("destination changed"));
                }
                // A non-directory at the root (a README, a stray file)
                // is not a skill — metadata on its SKILL.md would be
                // NotADirectory, which is not the probe's NotFound.
                if !entry
                    .file_type()
                    .map_err(|_| internal_error_message("destination changed"))?
                    .is_dir()
                {
                    continue;
                }
                let manifest = match std::fs::symlink_metadata(entry.path().join("SKILL.md")) {
                    Ok(meta) if !meta.is_file() => {
                        return Err(bad_request_error("destination changed"));
                    }
                    Ok(_) => true,
                    Err(error) if error.kind() == ErrorKind::NotFound => false,
                    Err(_) => return Err(internal_error_message("destination changed")),
                };
                if manifest {
                    names.push(
                        entry
                            .file_name()
                            .into_string()
                            .map_err(|_| bad_request_error("destination changed"))?,
                    );
                }
            }
            names.sort();
            Ok(names)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err(internal_error_message("destination changed")),
    }
}

/// The preview snapshot → revision-hash input.
struct Scan {
    rules_present: bool,
    dest_exists: bool,
    skills: Vec<String>,
    skipped: Vec<String>,
    hasher: sha2::Sha256,
}

/// One directory's sorted subtree — every regular file feeds the hash
/// by relative path, presence tag, length and bytes; a linked or
/// non-regular entry refuses before any open.
fn feed_tree(hash: &mut sha2::Sha256, dir: &Path, base: &Path) -> Result<(), SkyError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(internal_error_message("destination changed")),
    };
    let mut sorted = Vec::new();
    for entry in entries {
        sorted.push(
            entry
                .map_err(|_| internal_error_message("destination changed"))?
                .path(),
        );
    }
    sorted.sort();
    for path in sorted {
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|_| internal_error_message("destination changed"))?;
        let relative = path.strip_prefix(base).unwrap_or(&path).to_owned();
        feed_name(hash, relative.as_os_str().as_encoded_bytes());
        if meta.is_dir() {
            hash.update([2u8]);
            feed_tree(hash, &path, base)?;
            continue;
        }
        feed_file(hash, &path)?;
    }
    Ok(())
}

/// The whole preview snapshot — linked-root checks, occupancy and the
/// file feeds — runs off the executor as one unit.
fn scan(may_dir: &Path, home: &Path, source: &Source, profile: &str) -> Result<Scan, SkyError> {
    let profile_home = MayHomePaths::new(may_dir.to_path_buf()).profile_home(profile);
    let global_dest = MayHomePaths::new(may_dir.to_path_buf()).global_agents_md();
    let skills_root = profile_home.skills_dir();

    // Every anchor must resolve unlinked: `.may` itself, the profile's
    // skills root, the global rules destination — and the source paths
    // under the home (a linked `~/.claude` swaps the whole snapshot).
    check_linked(&skills_root, may_dir)?;
    check_linked(may_dir, may_dir)?;
    check_linked(&global_dest, may_dir)?;
    check_linked(&source.rules_file, home)?;
    check_linked(&source.skills_dir, home)?;

    let mut hasher = sha2::Sha256::new();
    let rules_present = feed_file(&mut hasher, &source.rules_file)?;
    let skills = skill_dirs(&source.skills_dir)?;
    for dir in &skills {
        feed_name(&mut hasher, dir.as_bytes());
        feed_tree(
            &mut hasher,
            &source.skills_dir.join(dir),
            &source.skills_dir,
        )?;
    }
    let dest_exists = feed_file(&mut hasher, &global_dest)?;
    let occupied = occupied_dirs(&skills_root)?;
    let skipped: Vec<String> = skills
        .iter()
        .filter(|name| occupied.contains(name))
        .cloned()
        .collect();
    for name in &skipped {
        feed_name(&mut hasher, name.as_bytes());
    }
    Ok(Scan {
        rules_present,
        dest_exists,
        skills,
        skipped,
        hasher,
    })
}

/// The validated child of a role's latest companion link — the row must
/// still exist, live in the parent's profile and carry the role's own
/// `rules_import` label; a stale or cross-profile link refuses, never
/// silently reads as "no import".
async fn role_child(
    db: &ChatDb,
    link: &CompanionLink,
    role: &str,
    profile: &str,
) -> SkyResult<String> {
    // The link's role pins the agent label the child row must carry.
    let expected = match role {
        r if r == role_of(ForeignAgent::Claude) => "claude",
        r if r == role_of(ForeignAgent::Codex) => "codex",
        _ => return Err(bad_request_error("destination changed")),
    };
    let row = db
        .get_session(&link.session_id)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| bad_request_error("destination changed"))?;
    if row.profile_id.as_deref() != Some(profile) || row.rules_import.as_deref() != Some(expected) {
        return Err(bad_request_error("destination changed"));
    }
    Ok(link.session_id.clone())
}

/// The preview — everything the confirmed start re-reads: validated
/// parent, source snapshot, destinations and the companion state.
async fn preview(store: &Store<'_>, req: &Request) -> SkyResult<Sheet> {
    let parent = store
        .db
        .get_session(&req.parent)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| bad_request_error("session not found"))?;
    if parent.profile_id.as_deref() != Some(req.profile.as_str())
        || parent.model.as_deref() != Some(req.model.as_str())
        || parent.reasoning_effort.as_deref() != req.effort.as_deref()
    {
        return Err(bad_request_error("session does not match"));
    }
    if !req.model.starts_with("flyco::") {
        return Err(bad_request_error("model must be a catalog model"));
    }
    let profile = store
        .db
        .get_profile(&req.profile)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| bad_request_error("profile not found"))?;
    if profile.environment != "local" {
        return Err(bad_request_error("rules import requires a local profile"));
    }
    let agent = ForeignAgent::from_label(&req.source)
        .ok_or_else(|| bad_request_error("unsupported source"))?;
    let source = Source {
        rules_file: agent.rules_file(store.home),
        skills_dir: agent.skills_dir(store.home),
        role: role_of(agent).to_owned(),
    };

    // One companions read per sheet: pick each role's latest link by
    // `created_at`, verify the row, then read its runtime — never an
    // N+1 over every link.
    let companions = store
        .db
        .companion_sessions_for(&req.parent)
        .await
        .map_err(internal_error)?;
    let mut latest: std::collections::HashMap<&str, &CompanionLink> =
        std::collections::HashMap::new();
    for link in &companions {
        if link.role != role_of(ForeignAgent::Claude) && link.role != role_of(ForeignAgent::Codex) {
            continue;
        }
        let replace = match latest.get(link.role.as_str()) {
            Some(current) => link.created_at > current.created_at,
            None => true,
        };
        if replace {
            latest.insert(link.role.as_str(), link);
        }
    }
    let mut child: Option<String> = None;
    let mut active = false;
    for (role, link) in latest {
        let child_id = role_child(store.db, link, role, &req.profile).await?;
        if link.role == source.role {
            child = Some(child_id.clone());
        }
        let waiting = store
            .db
            .get_session_runtime(&child_id)
            .await
            .map_err(internal_error)?
            .is_some_and(|runtime| {
                runtime.waiting_permission.is_some()
                    || runtime.waiting_workspace.is_some()
                    || runtime.waiting_ask_user.is_some()
                    || !runtime.open_questions.is_empty()
                    || runtime.state == SessionRuntimeState::Running
            });
        active |= waiting;
    }

    let report = blocking::unblock({
        let may_dir = store.may_dir.to_path_buf();
        let home = store.home.to_path_buf();
        let source = Source {
            rules_file: source.rules_file.clone(),
            skills_dir: source.skills_dir.clone(),
            role: source.role.clone(),
        };
        let profile = req.profile.clone();
        move || scan(&may_dir, &home, &source, &profile)
    })
    .await?;

    let Scan {
        rules_present,
        dest_exists,
        skills,
        skipped,
        mut hasher,
    } = report;
    for part in [
        req.parent.as_str(),
        req.profile.as_str(),
        req.model.as_str(),
        req.effort.as_deref().unwrap_or_default(),
        req.source.as_str(),
        child.as_deref().unwrap_or_default(),
        if active { "1" } else { "0" },
    ] {
        feed_name(&mut hasher, part.as_bytes());
    }
    let revision = hex::encode(hasher.finalize());

    Ok(Sheet {
        revision,
        has_rules: rules_present,
        has_global: dest_exists,
        skills,
        skipped,
        imported: Vec::new(),
        child,
        active,
    })
}

/// `POST /api/flyco/rules` — preview (`start` null) or confirmed start.
pub(crate) async fn handle(
    Json(req): Json<Request>,
    State(state): State<Arc<DaemonState>>,
) -> SkyResult<Json<Sheet>> {
    let home = MayConfig::home_dir().map_err(internal_error)?;
    let db = state.db();
    let store = Store {
        db: &db,
        may_dir: &state.may_dir,
        home: &home,
    };
    sheet(&store, &req, |agent| {
        open_import_session(&state, &home, &req, agent)
    })
    .await
    .map(Json)
}

/// The confirmed start — the second call, bound to the exact snapshot
/// the preview computed. A stale `start` refuses before any write.
async fn sheet<F: std::future::Future<Output = SkyResult<String>>>(
    store: &Store<'_>,
    req: &Request,
    open: impl FnOnce(ForeignAgent) -> F,
) -> SkyResult<Sheet> {
    let out = preview(store, req).await?;
    let Some(start) = req.start.as_deref() else {
        return Ok(out);
    };
    if start != out.revision {
        return Err(bad_request_error("destination changed"));
    }
    if out.active {
        return Err(bad_request_error("running"));
    }
    if !out.has_rules && out.skills.iter().all(|name| out.skipped.contains(name)) {
        return Err(bad_request_error("nothing to import"));
    }

    let agent = ForeignAgent::from_label(&req.source)
        .ok_or_else(|| bad_request_error("unsupported source"))?;
    let manager = SkillManager::from_profile_home(
        &MayHomePaths::new(store.may_dir.to_path_buf()).profile_home(&req.profile),
    );
    let report = copy_skills(&agent.skills_dir(store.home), &manager)
        .await
        .map_err(internal_error)?;

    let opened = if out.has_rules {
        Some(open(agent).await?)
    } else {
        None
    };
    let mut after = preview(store, req).await?;
    if opened.is_some() && opened != after.child {
        return Err(bad_request_error("import changed"));
    }
    after.imported = report.imported;
    after.skipped = report.skipped;
    Ok(after)
}

/// The native `rules_import` session flow — a fresh `may` session in
/// the parent's profile, locked to the parent's model and effort,
/// linked as this source's companion and fed `RulesImport::brief()`.
async fn open_import_session(
    state: &Arc<DaemonState>,
    home: &Path,
    req: &Request,
    agent: ForeignAgent,
) -> SkyResult<String> {
    let session_id = crate::sessions::create_session_for_profile(
        state,
        crate::sessions::SessionName::Generate,
        Some(&req.profile),
        &req.model,
    )
    .await?;
    state
        .db()
        .update_session(&session_id, None, None, Some(req.effort.as_deref()))
        .await
        .map_err(internal_error)?;
    state
        .db()
        .link_companion_session(&session_id, &req.parent, role_of(agent))
        .await
        .map_err(internal_error)?;
    let import = RulesImport::new(agent, home, &state.may_dir);
    state
        .db()
        .set_session_rules_import(&session_id, import.source())
        .await
        .map_err(internal_error)?;
    state.notify_ui_events(UiEventTopics::PROFILE_SESSIONS | UiEventTopics::SESSION_RUNTIMES);
    crate::chat::start_prompt_turn(
        state,
        ChatRequest {
            session_id: session_id.clone(),
            content: import.brief(),
            attachments: Vec::new(),
            hidden_context_xml: None,
            delivery_mode: crate::session::PendingUserMessageMode::default(),
            pending_entry_id: None,
        },
    )
    .await?;
    Ok(session_id)
}

/// Generic to the client — the raw error kind never leaves the module.
fn internal_error(_: impl std::fmt::Debug) -> SkyError {
    internal_error_message("May could not verify the rules import")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linked_root_refuses_every_source() {
        let root = tempfile::tempdir().expect("root");
        let may = root.path().join(".may");
        std::fs::create_dir_all(&may).expect("may");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, may.join("profiles")).expect("link");
        let err = check_linked(&may.join("profiles/x/skills"), &may).unwrap_err();
        assert_eq!(format!("{err}"), "destination changed");
    }

    #[test]
    fn a_hardlinked_or_special_file_refuses_before_open() {
        let root = tempfile::tempdir().expect("root");
        let first = root.path().join("first.md");
        std::fs::write(&first, "one").expect("seed");
        let linked = root.path().join("linked.md");
        std::fs::hard_link(&first, &linked).expect("hardlink");
        let mut hash = sha2::Sha256::new();
        let err = feed_file(&mut hash, &linked).unwrap_err();
        assert_eq!(format!("{err}"), "destination changed");
        // A FIFO never reaches open.
        std::process::Command::new("mkfifo")
            .arg(root.path().join("fifo"))
            .status()
            .expect("mkfifo");
        let mut hash = sha2::Sha256::new();
        let err = feed_file(&mut hash, &root.path().join("fifo")).unwrap_err();
        assert_eq!(format!("{err}"), "destination changed");
        // An absent file feeds only its marker — no collision with
        // present-but-empty.
        let mut hash = sha2::Sha256::new();
        assert!(!feed_file(&mut hash, &root.path().join("absent.md")).expect("absent"));
    }

    #[test]
    fn occupancy_names_every_existing_destination() {
        let home = tempfile::tempdir().expect("home");
        let skills = home.path().join("skills");
        std::fs::create_dir_all(skills.join("linting")).expect("dir");
        // An entry with no SKILL.md still claims the name.
        std::fs::create_dir_all(skills.join("notes")).expect("dir");
        let occupied = occupied_dirs(&skills).expect("occupied");
        assert_eq!(occupied, vec!["linting".to_owned(), "notes".to_owned()]);
    }

    /// A skills-only start checks the destination signature, copies,
    /// returns a fresh sheet — and never opens an import session.
    #[tokio::test]
    async fn skills_only_import_checks_the_destination_and_does_not_open_a_turn() {
        crate::test_support::install_global_executor();
        let home = tempfile::tempdir().unwrap();
        let may_dir = home.path().join(".may");
        std::fs::create_dir_all(&may_dir).unwrap();
        let db = ChatDb::open(&may_dir.join("history.db")).await.unwrap();
        let store = Store {
            db: &db,
            may_dir: &may_dir,
            home: home.path(),
        };
        let never_open = |_: ForeignAgent| async { panic!("skills-only import opened a turn") };
        let profile = db.ensure_default_profiles().await.unwrap();
        db.create_session_in_profile("parent", None, Some("flyco::test"), Some(&profile))
            .await
            .unwrap();
        let req = |start: Option<String>| Request {
            parent: "parent".into(),
            profile: profile.clone(),
            model: "flyco::test".into(),
            effort: None,
            source: "codex".into(),
            start,
        };
        let source = home.path().join(".codex/skills/linting");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("SKILL.md"),
            "---\nname: Local Skill\ndescription: local test\n---\n\n# Local Skill",
        )
        .unwrap();

        let before = sheet(&store, &req(None), never_open).await.unwrap();
        let dest = MayHomePaths::new(may_dir.clone())
            .profile_home(&profile)
            .skills_dir()
            .join("linting/SKILL.md");
        assert!(!dest.exists());

        // A destination change under the preview invalidates `start`.
        std::fs::write(may_dir.join("AGENTS.md"), "changed").unwrap();
        assert!(
            sheet(&store, &req(Some(before.revision)), never_open)
                .await
                .is_err()
        );
        assert!(!dest.exists());

        let fresh = sheet(&store, &req(None), never_open).await.unwrap();
        let after = sheet(&store, &req(Some(fresh.revision.clone())), never_open)
            .await
            .unwrap();
        assert!(dest.exists());
        assert_ne!(fresh.revision, after.revision);
        assert_eq!(after.imported, ["linting"]);
        assert!(after.child.is_none());
        assert_eq!(
            sheet(&store, &req(None), never_open).await.unwrap().skipped,
            ["linting"]
        );

        // A binding for a different profile refuses — the parent never
        // moves.
        let mut wrong = req(None);
        wrong.profile = "other".into();
        assert!(sheet(&store, &wrong, never_open).await.is_err());
    }
}
