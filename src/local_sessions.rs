//! Unified local harness session discovery and native payload snapshotting.
//!
//! Used by both `flyco handoff` and the interactive TUI's `/resume-claude`,
//! `/resume-codex`, `/resume-agy`, `/resume-devin` and `/resume-may` commands.
//! Every local session resumes on a cloud session running the **same**
//! harness, with its native transcript (or single-session SQLite database)
//! uploaded for `flycod` to materialize into that harness's native store.
//! May's upload is the same portable JSONL its daemon emits — messages and
//! referenced stored files, never the database itself.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flyco_core::{HandoffManifest, HarnessKind, LocalHandoff, SessionDetail, SessionSource};
use sha2::{Digest as _, Sha256};
use sqlx::Row as _;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::io::{AsyncReadExt as _, BufReader};
use tokio::process::Command;

use crate::cli::SessionSpec;
use crate::client::Api;
use crate::{Exit, Failure, Outcome};

pub(crate) mod may_import;

pub use may_import::MayImportSource;

/// One local harness session discovered on this machine.
#[derive(Debug, Clone)]
pub struct LocalSession {
    /// Harness that owns this local session.
    pub harness: HarnessKind,
    /// Harness-native conversation/session identifier.
    pub session_id: String,
    /// Backing transcript or database file on disk.
    pub source_path: PathBuf,
    /// Recorded working directory when available.
    pub cwd: Option<PathBuf>,
    /// Last modification timestamp for recency sorting.
    pub modified: SystemTime,
    /// Human-readable title (custom title, summary title, or first user prompt).
    pub title: String,
    /// A foreign transcript being imported *into* May — `Some` only on
    /// candidates produced by `may_import`; the source stays a local
    /// file and the destination `session_id` is the synthetic one.
    pub may_import: Option<MayImportSource>,
}

/// Resolved local git worktree context for optional patch upload.
#[derive(Debug, Clone)]
pub struct LocalRepo {
    /// `git rev-parse --show-toplevel`.
    pub root: PathBuf,
    /// `owner/name` parsed from `origin`.
    pub slug: String,
    /// Remote branch name tracked on `origin`.
    pub branch: String,
    /// `git merge-base HEAD origin/<branch>`.
    pub base_commit: String,
}

impl LocalRepo {
    /// Produces the binary diff against [`Self::base_commit`].
    ///
    /// # Errors
    /// Returns [`Failure`] when `git` fails.
    pub async fn patch(&self, include_untracked: bool) -> Outcome<Vec<u8>> {
        if !include_untracked {
            return Ok(
                git(&self.root, &["diff", "--binary", &self.base_commit, "--"])
                    .await?
                    .stdout,
            );
        }
        let index = std::env::temp_dir().join(format!("flyco-resume-{}.index", std::process::id()));
        let staged = async {
            git_env(
                &self.root,
                &[OsStr::new("read-tree"), OsStr::new(&self.base_commit)],
                &index,
            )
            .await?;
            git_env(&self.root, &[OsStr::new("add"), OsStr::new("-A")], &index).await?;
            git_env(
                &self.root,
                &[
                    OsStr::new("diff"),
                    OsStr::new("--cached"),
                    OsStr::new("--binary"),
                    OsStr::new(&self.base_commit),
                    OsStr::new("--"),
                ],
                &index,
            )
            .await
        }
        .await;
        let _ = std::fs::remove_file(&index);
        Ok(staged?.stdout)
    }
}

/// Human label for a harness.
#[must_use]
pub const fn harness_label(harness: HarnessKind) -> &'static str {
    match harness {
        HarnessKind::ClaudeCode => "claude",
        HarnessKind::Codex => "codex",
        HarnessKind::Devin => "devin",
        HarnessKind::Antigravity => "agy",
        HarnessKind::Pi => "pi",
        HarnessKind::May => "may",
    }
}

/// Discovers all local sessions for `harness`, sorted newest first.
///
/// When `worktree_filter` is `Some(root)`, only sessions whose recorded cwd
/// sits inside `root` are returned.
///
/// # Errors
/// Returns [`Failure`] on unexpected filesystem or database read failures.
pub async fn discover(
    harness: HarnessKind,
    worktree_filter: Option<&Path>,
) -> Outcome<Vec<LocalSession>> {
    let mut found = match harness {
        HarnessKind::ClaudeCode => discover_claude(worktree_filter).await?,
        HarnessKind::Codex => discover_codex(worktree_filter).await?,
        HarnessKind::Devin => discover_devin(worktree_filter).await?,
        HarnessKind::Antigravity => discover_antigravity(worktree_filter).await?,
        HarnessKind::May => discover_may(&home().join(".may/history.db"), worktree_filter).await?,
        // A local transcript import is built for every native harness but
        // Pi, which has none to discover.
        HarnessKind::Pi => Vec::new(),
    };
    found.sort_by_key(|session| std::cmp::Reverse(session.modified));
    Ok(found)
}

/// Resolves an explicit user query (filesystem path, exact session id, or
/// unambiguous prefix) to one local session of `harness`.
///
/// # Errors
/// Returns [`Failure`] when no session matches or the query is ambiguous.
pub async fn resolve_query(harness: HarnessKind, query: &str) -> Outcome<LocalSession> {
    let query = query.trim();
    if query.is_empty() {
        return Err(Failure::usage(
            "expected a session id, prefix, or file path",
        ));
    }

    let as_path = Path::new(query);
    if as_path.is_file()
        && let Some(session) = session_from_path(harness, as_path).await?
    {
        return Ok(session);
    }

    let all = discover(harness, None).await?;
    if let Some(exact) = all.iter().find(|s| s.session_id == query) {
        return Ok(exact.clone());
    }
    let mut iter = all
        .into_iter()
        .filter(|s| s.session_id.starts_with(query) || s.session_id.contains(query));
    match (iter.next(), iter.next()) {
        (None, _) => Err(Failure::problem(
            Exit::NotFoundOrConflict,
            format!(
                "no local {} session matches `{query}`",
                harness_label(harness)
            ),
        )),
        (Some(one), None) => Ok(one),
        (Some(_), Some(_)) => {
            let count = iter.count() + 2;
            Err(Failure::usage(format!(
                "ambiguous {} session query `{query}` ({count} matches) — pass a longer id",
                harness_label(harness)
            )))
        }
    }
}

/// Attempts to resolve local git worktree context from `dir`.
///
/// Returns `Ok(None)` when `dir` is not a git worktree or has no pushed
/// `origin/<branch>` merge-base (e.g., resuming a non-git or clean cloud repo
/// session directly from the TUI).
pub async fn try_local_repo(
    dir: &Path,
    repo_override: Option<&str>,
    branch_override: Option<&str>,
) -> Option<LocalRepo> {
    let root = PathBuf::from(
        git_text(dir, &["rev-parse", "--show-toplevel"])
            .await
            .ok()?,
    );
    let slug = if let Some(slug) = repo_override {
        slug.to_owned()
    } else {
        let url = git_text(&root, &["remote", "get-url", "origin"])
            .await
            .ok()?;
        repo_slug(&url)?
    };
    let branch = match branch_override {
        Some(branch) => branch.to_owned(),
        None => git_text(&root, &["branch", "--show-current"]).await.ok()?,
    };
    let remote_ref = format!("refs/remotes/origin/{branch}");
    git(&root, &["rev-parse", "--verify", "--quiet", &remote_ref])
        .await
        .ok()?;
    let base_commit = git_text(&root, &["merge-base", "HEAD", &remote_ref])
        .await
        .ok()?;
    Some(LocalRepo {
        root,
        slug,
        branch,
        base_commit,
    })
}

/// Strict git worktree resolution used by `flyco handoff`.
///
/// # Errors
/// Returns [`Failure`] with an actionable usage error when `dir` is not a
/// pushed git checkout.
pub async fn require_local_repo(
    dir: &Path,
    repo: Option<&str>,
    branch: Option<&str>,
) -> Outcome<LocalRepo> {
    let root = PathBuf::from(
        git_text(dir, &["rev-parse", "--show-toplevel"])
            .await
            .map_err(|_| Failure::usage("`flyco handoff` runs inside a git worktree"))?,
    );
    let slug = if let Some(slug) = repo {
        slug.to_owned()
    } else {
        let url = git_text(&root, &["remote", "get-url", "origin"])
            .await
            .map_err(|_| {
                Failure::usage("no `origin` remote to infer the repo from — pass `--repo`")
            })?;
        repo_slug(&url).ok_or_else(|| {
            Failure::usage(format!(
                "cannot read owner/name out of `origin` ({url}) — pass `--repo`"
            ))
        })?
    };
    let branch = match branch {
        Some(branch) => branch.to_owned(),
        None => git_text(&root, &["branch", "--show-current"])
            .await
            .map_err(|_| {
                Failure::usage("HEAD is detached — name the remote branch with `--branch`")
            })?,
    };
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let exists = git(&root, &["rev-parse", "--verify", "--quiet", &remote_ref])
        .await
        .is_ok();
    if !exists {
        return Err(Failure::usage(format!(
            "`origin/{branch}` is not known locally — `git fetch`, or the branch is local-only \
             and `--branch` should name a pushed one"
        )));
    }
    let base_commit = git_text(&root, &["merge-base", "HEAD", &remote_ref])
        .await
        .map_err(|_| {
            Failure::usage(format!(
                "HEAD and `origin/{branch}` share no commit — nothing to base a patch on"
            ))
        })?;
    Ok(LocalRepo {
        root,
        slug,
        branch,
        base_commit,
    })
}

/// `git@github.com:owner/name`, `https://github.com/owner/name`, or
/// `ssh://git@github.com/owner/name` -> `owner/name`.
#[must_use]
pub fn repo_slug(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches(".git").trim_end_matches('/');
    let path = if let Some(scp) = url.strip_prefix("git@") {
        scp.split(':').nth(1)?
    } else {
        let path = url.split_once("://").map_or(url, |(_, rest)| rest);
        path.split_once('/')?.1
    };
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// Creates a same-harness cloud session seeded with `session`'s native
/// transcript payload and optional local git working-tree patch.
///
/// Completes the upload manifest so provisioning starts and returns the
/// created [`SessionDetail`].
///
/// # Errors
/// Returns [`Failure`] on snapshot, session creation, or upload errors.
#[expect(
    clippy::too_many_lines,
    reason = "the handoff walks create, env, both uploads and the manifest in one pass"
)]
pub async fn resume_to_cloud(
    api: &Api,
    session: &LocalSession,
    local_repo: Option<&LocalRepo>,
    mut spec: SessionSpec,
    extra_message: Option<String>,
    include_untracked: bool,
) -> Outcome<SessionDetail> {
    let may = session.harness == HarnessKind::May;
    if may {
        // A May resume is history only — its prompt arrives as the
        // synced conversation, so a follow-up message or a local patch
        // would land before the rows it precedes.
        if extra_message
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        {
            return Err(Failure::usage("a May resume carries no follow-up message"));
        }
        if include_untracked {
            return Err(Failure::usage(
                "a May resume carries no working-tree patch — drop `--include-untracked`",
            ));
        }
        if spec.model_account_id.is_none() {
            return Err(Failure::usage(
                "May needs the model account its inference bills to — pick one first",
            ));
        }
        if spec.repo.is_empty() && local_repo.is_none() {
            return Err(Failure::usage(
                "a May resume needs the repository the session runs against",
            ));
        }
    }
    let (patch, base_commit, local_workdir) = if may {
        // The destination applies its own workdir's state — the source's
        // local path and base commit are never sent.
        (Vec::new(), String::new(), String::new())
    } else if let Some(repo) = local_repo {
        let patch = repo.patch(include_untracked).await?;
        (
            patch,
            repo.base_commit.clone(),
            repo.root.display().to_string(),
        )
    } else {
        let workdir = session
            .cwd
            .as_ref()
            .map_or_default(|p| p.display().to_string());
        (Vec::new(), String::new(), workdir)
    };

    let env = std::mem::take(&mut spec.env);
    let repo_explicit = !spec.repo.is_empty();
    if spec.repo.is_empty()
        && let Some(repo) = local_repo
    {
        spec.repo.push(repo.slug.clone());
    }
    spec.resolve_runtime(api).await?;

    let prompt = extra_message.unwrap_or_default();
    let mut request = spec.to_request(session.harness, prompt)?;
    // A requested `--repo`/`--branch` pair is authoritative — the local
    // checkout fills them only when the caller left it to be inferred.
    if let Some(repo) = local_repo
        && let Some(first) = request.repos.first_mut()
        && !(may && repo_explicit)
    {
        *first = flyco_core::RepoSelection {
            repo: repo.slug.clone(),
            branch: Some(repo.branch.clone()),
        };
    }
    request.source = Some(SessionSource::LocalHandoff(LocalHandoff {
        harness: session.harness,
        // A foreign import names the synthetic source — provenance only;
        // the local session id never crosses the wire as a lookup.
        session_id: session.may_import.map_or_else(
            || session.session_id.clone(),
            |source| source.synthetic_id().to_owned(),
        ),
        base_commit,
        local_workdir,
    }));

    let payload = if may {
        Payload::Bytes(may_payload(session).await?)
    } else {
        Payload::File(snapshot_payload(session).await?)
    };
    let headers: &[(&str, &str)] = match &spec.idempotency_key {
        Some(key) => &[("Idempotency-Key", key.as_str())],
        None => &[],
    };
    let created: SessionDetail = match api
        .post_with_headers("/v1/sessions", &request, headers)
        .await
    {
        Ok(detail) => detail,
        Err(error) => {
            payload.cleanup().await;
            return Err(error);
        }
    };
    let id = created.summary.id;
    if let Err(error) = crate::session::set_env(api, &id, &env).await {
        payload.cleanup().await;
        // A 429 or budget answer already refused more requests — the
        // reservation stays; no cleanup request is spent on it.
        if error.retry_after.is_some() || error.budget_exhausted {
            return Err(error);
        }
        let _ = archive_on_abort(api, id).await;
        return Err(error);
    }

    let uploaded = match payload {
        Payload::File(file) => {
            let result = upload(api, id, &patch, &file).await;
            let _ = tokio::fs::remove_file(&file).await;
            result
        }
        Payload::Bytes(bytes) => {
            // Only a PUT failure is undone — `complete`'s own answer
            // could have landed the manifest, so it never archives.
            match upload_bytes(api, id, &patch, bytes).await {
                Err(failure) => {
                    if failure.retry_after.is_some() || failure.budget_exhausted {
                        return Err(failure);
                    }
                    let _ = archive_on_abort(api, id).await;
                    return Err(failure);
                }
                Ok(manifest) => return complete_handoff(api, id, manifest).await.map(|()| created),
            }
        }
    };
    if let Err(failure) = uploaded {
        if failure.retry_after.is_some() || failure.budget_exhausted {
            return Err(failure);
        }
        let _ = archive_on_abort(api, id).await;
        return Err(failure);
    }
    Ok(created)
}

/// The upload a handoff carries — a snapshot file for the path-backed
/// harnesses, in-memory bytes for May's own JSONL.
enum Payload {
    /// A temp snapshot removed after the run.
    File(PathBuf),
    /// May's portable dump — never spooled to disk.
    Bytes(Vec<u8>),
}

impl Payload {
    /// Drops the snapshot a create that never reached upload left behind.
    async fn cleanup(&self) {
        if let Self::File(path) = self {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

async fn archive_on_abort(api: &Api, id: flyco_core::SessionId) -> Outcome<()> {
    api.post_json_empty(
        &format!("/v1/sessions/{id}/archive"),
        &serde_json::json!({}),
    )
    .await
}

async fn upload(api: &Api, id: flyco_core::SessionId, patch: &[u8], payload: &Path) -> Outcome<()> {
    api.put_bytes(&format!("/v1/sessions/{id}/handoff/patch"), patch.to_vec())
        .await?;
    api.put_file(&format!("/v1/sessions/{id}/handoff/transcript"), payload)
        .await?;
    let transcript_sha256 = sha256_file(payload).await?;
    let transcript_bytes = tokio::fs::metadata(payload)
        .await
        .map_err(|error| Failure::transport(format!("{}: {error}", payload.display())))?
        .len();
    complete_handoff(
        api,
        id,
        HandoffManifest {
            patch_sha256: hex::encode(Sha256::digest(patch)),
            patch_bytes: patch.len() as u64,
            transcript_sha256,
            transcript_bytes,
        },
    )
    .await
}

/// May's object uploads — the transcript stays in memory end to end;
/// the patch slot still PUTs (empty) because the manifest names both
/// objects. The manifest comes back for the caller to send: `complete`'s
/// outcome must stay distinct from a PUT failure (see `resume_to_cloud`).
async fn upload_bytes(
    api: &Api,
    id: flyco_core::SessionId,
    patch: &[u8],
    payload: Vec<u8>,
) -> Outcome<HandoffManifest> {
    let manifest = HandoffManifest {
        patch_sha256: hex::encode(Sha256::digest(patch)),
        patch_bytes: patch.len() as u64,
        transcript_sha256: hex::encode(Sha256::digest(&payload)),
        transcript_bytes: payload.len() as u64,
    };
    api.put_bytes(&format!("/v1/sessions/{id}/handoff/patch"), patch.to_vec())
        .await?;
    api.put_bytes(&format!("/v1/sessions/{id}/handoff/transcript"), payload)
        .await?;
    Ok(manifest)
}

async fn complete_handoff(
    api: &Api,
    id: flyco_core::SessionId,
    manifest: HandoffManifest,
) -> Outcome<()> {
    api.post_json_empty(&format!("/v1/sessions/{id}/handoff/complete"), &manifest)
        .await?;
    Ok(())
}

/// Produces a self-contained snapshot file of `session`'s native payload.
///
/// - Claude Code & Codex: verbatim copy of the JSONL file.
/// - Antigravity: SQLite `VACUUM INTO` snapshot of `conversations/<id>.db` so
///   uncheckpointed WAL frames are merged cleanly into one `.db` file.
/// - Devin: extracts a single-session standalone SQLite `sessions.db` with
///   only `session.session_id`'s rows so the user's multi-gigabyte local
///   database is never uploaded whole.
///
/// # Errors
/// Returns [`Failure`] on I/O or SQLite snapshot failures.
pub async fn snapshot_payload(session: &LocalSession) -> Outcome<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dest = std::env::temp_dir().join(format!(
        "flyco-native-resume-{}-{stamp}.payload",
        std::process::id()
    ));
    match session.harness {
        HarnessKind::ClaudeCode | HarnessKind::Codex => {
            tokio::fs::copy(&session.source_path, &dest)
                .await
                .map_err(|error| {
                    Failure::transport(format!("{}: {error}", session.source_path.display()))
                })?;
        }
        HarnessKind::Antigravity => {
            snapshot_sqlite_single_db(&session.source_path, &dest).await?;
        }
        HarnessKind::Devin => {
            extract_devin_single_session(&session.source_path, &session.session_id, &dest).await?;
        }
        HarnessKind::Pi | HarnessKind::May => {
            return Err(Failure::usage(format!(
                "a local transcript import is not supported for `{}`",
                harness_label(session.harness)
            )));
        }
    }
    Ok(dest)
}

/// Snapshots a standalone SQLite database (Antigravity `conversations/<id>.db`)
/// into `dest` via `VACUUM INTO`, folding any active WAL frames safely without
/// mutating the source file.
async fn snapshot_sqlite_single_db(source: &Path, dest: &Path) -> Outcome<()> {
    let _ = tokio::fs::remove_file(dest).await;
    let opts = SqliteConnectOptions::new()
        .filename(source)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5));
    if let Ok(pool) = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
    {
        let result = sqlx::query("VACUUM INTO ?")
            .bind(dest.display().to_string())
            .execute(&pool)
            .await;
        pool.close().await;
        if result.is_ok() && dest.is_file() {
            return Ok(());
        }
        let _ = tokio::fs::remove_file(dest).await;
    }
    // Fallback when SQLite cannot VACUUM INTO (e.g., immutable snapshot): copy bytes directly.
    tokio::fs::copy(source, dest)
        .await
        .map_err(|error| Failure::transport(format!("{}: {error}", source.display())))?;
    Ok(())
}

/// Extracts one Devin session (`session_id`) out of `source_db` into `dest_db`.
///
/// Preserves the full schema and migration metadata (`refinery_schema_history`,
/// `app_state`, and all `session_id`-scoped tables).
///
/// # Errors
/// Returns [`Failure`] when the source database cannot be read or the session
/// is absent.
#[expect(
    clippy::too_many_lines,
    reason = "copies sqlite schema and session-scoped rows in one pass"
)]
pub async fn extract_devin_single_session(
    source_db: &Path,
    session_id: &str,
    dest_db: &Path,
) -> Outcome<()> {
    let _ = tokio::fs::remove_file(dest_db).await;

    let src_opts = SqliteConnectOptions::new()
        .filename(source_db)
        .read_only(true)
        .busy_timeout(Duration::from_secs(5));
    let src_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(src_opts)
        .await
        .map_err(|error| Failure::transport(format!("{}: {error}", source_db.display())))?;

    let exists: Option<String> = sqlx::query_scalar("SELECT id FROM sessions WHERE id = ?")
        .bind(session_id)
        .fetch_optional(&src_pool)
        .await
        .map_err(|error| Failure::transport(format!("reading devin sessions.db: {error}")))?;
    if exists.is_none() {
        src_pool.close().await;
        return Err(Failure::problem(
            Exit::NotFoundOrConflict,
            format!("no Devin session `{session_id}` in {}", source_db.display()),
        ));
    }

    // Read DDL definitions in deterministic order: tables -> virtual tables -> indexes -> triggers.
    let ddl_rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT type, name, sql FROM sqlite_master \
         WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' \
         ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'index' THEN 1 WHEN 'trigger' THEN 2 ELSE 3 END, name",
    )
    .fetch_all(&src_pool)
    .await
    .map_err(|error| Failure::transport(format!("reading devin schema: {error}")))?;

    let dst_opts = SqliteConnectOptions::new()
        .filename(dest_db)
        .create_if_missing(true);
    let dst_pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(dst_opts)
        .await
        .map_err(|error| Failure::transport(format!("{}: {error}", dest_db.display())))?;

    // Skip FTS5 shadow tables (created automatically by CREATE VIRTUAL TABLE).
    let fts_bases: Vec<String> = ddl_rows
        .iter()
        .filter(|(kind, _, sql)| {
            kind == "table"
                && sql
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE"))
        })
        .map(|(_, name, _)| name.clone())
        .collect();

    let is_fts_shadow = |name: &str| {
        fts_bases.iter().any(|base| {
            name.strip_prefix(base).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "_data" | "_idx" | "_content" | "_docsize" | "_config"
                )
            })
        })
    };

    for (_, name, sql) in &ddl_rows {
        if is_fts_shadow(name) {
            continue;
        }
        if let Some(stmt) = sql {
            sqlx::query(sqlx::AssertSqlSafe(stmt.clone()))
                .execute(&dst_pool)
                .await
                .map_err(|error| {
                    Failure::transport(format!("replaying devin DDL `{name}`: {error}"))
                })?;
        }
    }

    // Attach source read-only to copy rows efficiently inside SQLite without
    // marshaling large blobs through Rust.
    sqlx::query("ATTACH DATABASE ? AS src")
        .bind(format!("file:{}?mode=ro", source_db.display()))
        .execute(&dst_pool)
        .await
        .map_err(|error| Failure::transport(format!("attaching devin source db: {error}")))?;

    let tables: Vec<String> = ddl_rows
        .iter()
        .filter(|(kind, name, sql)| {
            kind == "table"
                && !is_fts_shadow(name)
                && !sql
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE"))
        })
        .map(|(_, name, _)| name.clone())
        .collect();

    for table in &tables {
        // Inspect table columns so forward-compatible schemas copy cleanly.
        let pragma = format!("PRAGMA src.table_info(\"{table}\")");
        let col_rows = sqlx::query(sqlx::AssertSqlSafe(pragma))
            .fetch_all(&dst_pool)
            .await
            .map_err(|error| Failure::transport(format!("inspecting `{table}`: {error}")))?;
        let cols: Vec<String> = col_rows
            .iter()
            .filter_map(|r| r.try_get::<String, _>("name").ok())
            .collect();
        if cols.is_empty() {
            continue;
        }
        let col_list = cols
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(", ");

        let copy_res = if table == "sessions" {
            let q = format!(
                "INSERT INTO main.\"{table}\" ({col_list}) \
                 SELECT {col_list} FROM src.\"{table}\" WHERE id = ?"
            );
            sqlx::query(sqlx::AssertSqlSafe(q))
                .bind(session_id)
                .execute(&dst_pool)
                .await
        } else if cols.iter().any(|c| c == "session_id") {
            let q = format!(
                "INSERT INTO main.\"{table}\" ({col_list}) \
                 SELECT {col_list} FROM src.\"{table}\" WHERE session_id = ?"
            );
            sqlx::query(sqlx::AssertSqlSafe(q))
                .bind(session_id)
                .execute(&dst_pool)
                .await
        } else if matches!(table.as_str(), "refinery_schema_history" | "app_state") {
            let q = format!(
                "INSERT INTO main.\"{table}\" ({col_list}) SELECT {col_list} FROM src.\"{table}\""
            );
            sqlx::query(sqlx::AssertSqlSafe(q)).execute(&dst_pool).await
        } else {
            continue;
        };
        copy_res.map_err(|error| {
            Failure::transport(format!("copying devin table `{table}`: {error}"))
        })?;
    }

    let _ = sqlx::query("DETACH DATABASE src").execute(&dst_pool).await;
    dst_pool.close().await;
    src_pool.close().await;
    Ok(())
}

fn home() -> PathBuf {
    std::env::home_dir().expect("a home directory")
}

async fn session_from_path(harness: HarnessKind, path: &Path) -> Outcome<Option<LocalSession>> {
    match harness {
        HarnessKind::ClaudeCode => claude_session(path, None).await,
        HarnessKind::Codex => codex_session(path, None).await,
        HarnessKind::Antigravity => {
            let id = path
                .file_stem()
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned();
            if id.is_empty() {
                return Ok(None);
            }
            Ok(Some(LocalSession {
                harness: HarnessKind::Antigravity,
                title: id.clone(),
                session_id: id,
                source_path: path.to_path_buf(),
                cwd: None,
                modified: mtime(path).await,
                may_import: None,
            }))
        }
        // Devin and May's lookups live in their `history.db`/`sessions.db`
        // discovers — a path is never a session; Pi has none.
        HarnessKind::Devin | HarnessKind::Pi | HarnessKind::May => Ok(None),
    }
}

async fn discover_claude(worktree_filter: Option<&Path>) -> Outcome<Vec<LocalSession>> {
    let dir = home().join(".claude/projects");
    let Some(mut projects) = read_dir(&dir).await else {
        return Ok(Vec::new());
    };
    let encoded_prefix = worktree_filter.map(claude_project_dir);
    let mut found = Vec::new();
    while let Some(project) = entries_next(&mut projects).await {
        if let Some(prefix) = &encoded_prefix
            && !project.file_name().to_string_lossy().starts_with(prefix)
        {
            continue;
        }
        let Some(mut files) = read_dir(&project.path()).await else {
            continue;
        };
        while let Some(file) = entries_next(&mut files).await {
            let path = file.path();
            if path.extension() != Some(OsStr::new("jsonl")) {
                continue;
            }
            if let Some(session) = claude_session(&path, worktree_filter).await? {
                found.push(session);
            }
        }
    }
    Ok(found)
}

fn claude_project_dir(dir: &Path) -> String {
    dir.display()
        .to_string()
        .chars()
        .map(|c| match c {
            '/' | '.' | '_' => '-',
            other => other,
        })
        .collect()
}

async fn claude_session(
    path: &Path,
    worktree_filter: Option<&Path>,
) -> Outcome<Option<LocalSession>> {
    let mut cwd: Option<PathBuf> = None;
    let mut custom_title = String::new();
    let mut first_prompt = String::new();

    for line in head_lines(path, 64 * 1024).await? {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if cwd.is_none()
            && let Some(dir) = entry.get("cwd").and_then(|value| value.as_str())
        {
            cwd = Some(PathBuf::from(dir));
        }
        if custom_title.is_empty()
            && let Some(name) = entry.get("customTitle").and_then(|value| value.as_str())
        {
            name.clone_into(&mut custom_title);
        }
        if first_prompt.is_empty()
            && entry.get("type").and_then(|v| v.as_str()) == Some("user")
            && !entry
                .get("isMeta")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            && let Some(text) = extract_claude_user_text(&entry["message"]["content"])
            && is_title_prompt(&text)
        {
            first_prompt = first_line_preview(&text, 96);
        }
        if cwd.is_some() && !custom_title.is_empty() {
            break;
        }
    }

    if let Some(root) = worktree_filter {
        let Some(ref dir) = cwd else {
            return Ok(None);
        };
        if !dir.starts_with(root) {
            return Ok(None);
        }
    }

    let Some(session_id) = path.file_stem().and_then(OsStr::to_str).map(str::to_owned) else {
        return Ok(None);
    };
    let title = if !custom_title.is_empty() {
        custom_title
    } else if !first_prompt.is_empty() {
        first_prompt
    } else {
        session_id.clone()
    };
    Ok(Some(LocalSession {
        harness: HarnessKind::ClaudeCode,
        session_id,
        source_path: path.to_path_buf(),
        cwd,
        modified: mtime(path).await,
        title,
        may_import: None,
    }))
}

fn extract_claude_user_text(content: &serde_json::Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(blocks) = content.as_array() {
        for block in blocks {
            if block.get("type").and_then(|v| v.as_str()) == Some("text")
                && let Some(text) = block.get("text").and_then(|v| v.as_str())
            {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

async fn discover_codex(worktree_filter: Option<&Path>) -> Outcome<Vec<LocalSession>> {
    let dir = home().join(".codex/sessions");
    let Some(mut years) = read_dir(&dir).await else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    while let Some(year) = entries_next(&mut years).await {
        let Some(mut months) = read_dir(&year.path()).await else {
            continue;
        };
        while let Some(month) = entries_next(&mut months).await {
            let Some(mut days) = read_dir(&month.path()).await else {
                continue;
            };
            while let Some(day) = entries_next(&mut days).await {
                let Some(mut files) = read_dir(&day.path()).await else {
                    continue;
                };
                while let Some(file) = entries_next(&mut files).await {
                    let path = file.path();
                    if path.extension() != Some(OsStr::new("jsonl")) {
                        continue;
                    }
                    if let Some(session) = codex_session(&path, worktree_filter).await? {
                        found.push(session);
                    }
                }
            }
        }
    }
    Ok(found)
}

async fn codex_session(
    path: &Path,
    worktree_filter: Option<&Path>,
) -> Outcome<Option<LocalSession>> {
    let lines = head_lines(path, 64 * 1024).await?;
    let Some(first) = lines.first() else {
        return Ok(None);
    };
    let Ok(meta_line) = serde_json::from_str::<serde_json::Value>(first) else {
        return Ok(None);
    };
    let meta = &meta_line["payload"];
    let (Some(id), Some(cwd)) = (
        meta["id"].as_str().map(str::to_owned),
        meta["cwd"].as_str().map(PathBuf::from),
    ) else {
        return Ok(None);
    };
    if let Some(root) = worktree_filter
        && !cwd.starts_with(root)
    {
        return Ok(None);
    }

    let mut title = String::new();
    for line in lines.iter().skip(1) {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let candidate =
            if entry["type"] == "event_msg" && entry["payload"]["type"] == "user_message" {
                entry["payload"]["message"].as_str().map(str::to_owned)
            } else if entry["type"] == "response_item"
                && entry["payload"]["type"] == "message"
                && entry["payload"]["role"] == "user"
            {
                entry["payload"]["content"].as_array().and_then(|parts| {
                    parts.iter().find_map(|part| {
                        part.get("text").and_then(|t| t.as_str()).map(str::to_owned)
                    })
                })
            } else {
                None
            };
        if let Some(text) = candidate
            && is_title_prompt(&text)
        {
            title = first_line_preview(&text, 96);
            break;
        }
    }
    if title.is_empty() {
        title.clone_from(&id);
    }

    Ok(Some(LocalSession {
        harness: HarnessKind::Codex,
        session_id: id,
        source_path: path.to_path_buf(),
        cwd: Some(cwd),
        modified: mtime(path).await,
        title,
        may_import: None,
    }))
}

async fn discover_devin(worktree_filter: Option<&Path>) -> Outcome<Vec<LocalSession>> {
    let db_path = home().join(".local/share/devin/cli/sessions.db");
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .read_only(true)
        .busy_timeout(Duration::from_secs(3));
    let Ok(pool) = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
    else {
        return Ok(Vec::new());
    };

    let rows: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT id, working_directory, title, last_activity_at \
         FROM sessions WHERE hidden = 0 ORDER BY last_activity_at DESC LIMIT 250",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    pool.close().await;

    let mut found = Vec::new();
    for (id, working_directory, title, last_activity_at) in rows {
        let cwd = PathBuf::from(&working_directory);
        if let Some(root) = worktree_filter
            && !cwd.starts_with(root)
        {
            continue;
        }
        let modified = if last_activity_at > 0 {
            UNIX_EPOCH + Duration::from_secs(last_activity_at.cast_unsigned())
        } else {
            UNIX_EPOCH
        };
        let label = title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map_or_else(|| id.clone(), |t| first_line_preview(t, 96));
        found.push(LocalSession {
            harness: HarnessKind::Devin,
            session_id: id,
            source_path: db_path.clone(),
            cwd: Some(cwd),
            modified,
            title: label,
            may_import: None,
        });
    }
    Ok(found)
}

/// The reader `flycod`'s checkpoint machinery uses — the shared stored-file
/// rules prepended to the JSONL emitter, exactly the two scripts the daemon
/// runs, one `python3 -I -c`.
const MAY_READ_HELPER: &str = concat!(
    include_str!("../daemon/src/harness/may/scripts/checkpoint_files.py"),
    include_str!("../daemon/src/harness/may/scripts/read_checkpoint.py")
);

/// A May session's id is a word name — the shape `check_handoff_source`
/// requires of the upload's `source_session` on the other end.
fn may_source_name(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// One `sessions` row as the picker wants it — `unixepoch` answers NULL
/// on a timestamp SQLite cannot read, which surfaces rather than sorts.
type MaySessionRow = (String, Option<String>, Option<String>, Option<i64>, bool);

/// Discovers May sessions in `db_path` — a local `history.db` — that commit
/// at least one user prompt, newest first.
///
/// A missing database is an empty list; every other read failure is
/// surfaced, never swallowed into "no sessions".
///
/// # Errors
/// Returns [`Failure`] when the database cannot be opened or read.
pub async fn discover_may(
    db_path: &Path,
    worktree_filter: Option<&Path>,
) -> Outcome<Vec<LocalSession>> {
    if !db_path.is_file() {
        return Ok(Vec::new());
    }
    let opts = SqliteConnectOptions::new()
        .filename(db_path)
        .read_only(true)
        .busy_timeout(Duration::from_secs(3));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await
        .map_err(|error| Failure::transport(format!("{}: {error}", db_path.display())))?;
    // Only a session that commits a user prompt can resume — a
    // side-question-only conversation has no history to carry.
    let rows: Vec<MaySessionRow> = sqlx::query_as(
        "SELECT s.id, s.title, s.cwd, unixepoch(s.updated_at), s.archived FROM sessions s          WHERE EXISTS (SELECT 1 FROM messages m WHERE m.session_id = s.id AND m.role = 'user')          ORDER BY s.updated_at DESC",
    )
    .fetch_all(&pool)
    .await
    .map_err(|error| Failure::transport(format!("reading {}: {error}", db_path.display())))?;
    pool.close().await;

    let mut found = Vec::new();
    for (id, title, cwd, updated, archived) in rows {
        let cwd = cwd
            .map(|dir| dir.trim().to_owned())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from);
        if let Some(root) = worktree_filter {
            let Some(dir) = &cwd else { continue };
            if !dir.starts_with(root) {
                continue;
            }
        }
        let Some(updated) = updated else {
            return Err(Failure::transport(format!(
                "session `{id}` in {} has an unreadable timestamp",
                db_path.display()
            )));
        };
        let mut label = title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map_or_else(|| id.clone(), |t| first_line_preview(t, 96));
        if archived {
            label = format!("[archived] {label}");
        }
        found.push(LocalSession {
            harness: HarnessKind::May,
            session_id: id,
            source_path: db_path.to_owned(),
            cwd,
            modified: UNIX_EPOCH + Duration::from_secs(updated.max(0).cast_unsigned()),
            title: label,
            may_import: None,
        });
    }
    Ok(found)
}

/// `true` when `dump` commits at least one user prompt — the check the
/// import runs again on the other end.
fn may_dump_has_prompt(dump: &[u8]) -> bool {
    dump.split(|byte| *byte == b'\n').any(|line| {
        serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|record| {
            record.get("type").and_then(|t| t.as_str()) == Some("message")
                && record.get("role").and_then(|r| r.as_str()) == Some("user")
        })
    })
}

/// Reads one May session's portable JSONL payload — the same dump the
/// daemon's own checkpoint read emits — straight from the local
/// `history.db`, never the database file itself.
///
/// # Errors
/// Returns [`Failure`] when the session is not a resumable May
/// conversation or its read fails — before anything provisions.
pub async fn may_payload(session: &LocalSession) -> Outcome<Vec<u8>> {
    if session.may_import.is_some() {
        // A foreign pick translates into the same portable dump —
        // locally, before any request.
        return may_import::import_payload(session).await;
    }
    if !may_source_name(&session.session_id) {
        return Err(Failure::usage(format!(
            "`{}` is not a resumable May session name",
            session.session_id
        )));
    }
    let limit = flyco_core::may::MAY_UPLOAD_BYTES_MAX.to_string();
    let read = Command::new("python3")
        .args(["-I", "-c", MAY_READ_HELPER])
        .arg(&session.source_path)
        .arg(&session.session_id)
        .arg(limit)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .map_err(|_| {
            Failure::problem(
                Exit::Problem,
                "the local May transcript read timed out".to_owned(),
            )
        })?
        .map_err(|error| Failure::transport(format!("python3: {error}")))?;
    if !output.status.success() {
        return Err(Failure::problem(
            Exit::Problem,
            format!(
                "the local May session `{}` could not be read",
                session.session_id
            ),
        ));
    }
    if output.stdout.is_empty() {
        return Err(Failure::problem(
            Exit::NotFoundOrConflict,
            format!(
                "no May session `{}` in {}",
                session.session_id,
                session.source_path.display()
            ),
        ));
    }
    if !may_dump_has_prompt(&output.stdout) {
        return Err(Failure::usage(format!(
            "the local May session `{}` commits no user prompt — nothing to resume",
            session.session_id
        )));
    }
    if output.stdout.len() as u64 > flyco_core::HANDOFF_TRANSCRIPT_BYTES_MAX {
        return Err(Failure::problem(
            Exit::Problem,
            "the local May transcript is over the handoff ceiling".to_owned(),
        ));
    }
    Ok(output.stdout)
}

async fn discover_antigravity(worktree_filter: Option<&Path>) -> Outcome<Vec<LocalSession>> {
    let base = home().join(".gemini/antigravity-cli");
    let conv_dir = base.join("conversations");
    if !conv_dir.is_dir() {
        return Ok(Vec::new());
    }

    let summaries_db = base.join("conversation_summaries.db");
    if summaries_db.is_file()
        && let Ok(sessions) =
            discover_antigravity_from_summaries(&summaries_db, &conv_dir, worktree_filter).await
        && !sessions.is_empty()
    {
        return Ok(sessions);
    }

    // Fallback: scan `conversations/*.db`.
    let Some(mut entries) = read_dir(&conv_dir).await else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    while let Some(entry) = entries_next(&mut entries).await {
        let path = entry.path();
        if path.extension() != Some(OsStr::new("db")) {
            continue;
        }
        let Some(id) = path.file_stem().and_then(OsStr::to_str).map(str::to_owned) else {
            continue;
        };
        if worktree_filter.is_some() {
            // Without summary metadata, we cannot match a worktree path reliably.
            continue;
        }
        let modified = mtime(&path).await;
        found.push(LocalSession {
            harness: HarnessKind::Antigravity,
            title: id.clone(),
            session_id: id,
            source_path: path,
            cwd: None,
            modified,
            may_import: None,
        });
    }
    Ok(found)
}

async fn discover_antigravity_from_summaries(
    summaries_db: &Path,
    conv_dir: &Path,
    worktree_filter: Option<&Path>,
) -> Result<Vec<LocalSession>, sqlx::Error> {
    let opts = SqliteConnectOptions::new()
        .filename(summaries_db)
        .read_only(true)
        .busy_timeout(Duration::from_secs(3));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts)
        .await?;

    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT conversation_id, title, preview, workspace_uris \
         FROM conversation_summaries \
         WHERE parent_conversation_id = '' \
         ORDER BY last_modified_time DESC LIMIT 250",
    )
    .fetch_all(&pool)
    .await?;
    pool.close().await;

    let mut found = Vec::new();
    for (id, title, preview, workspace_uris) in rows {
        let db_path = conv_dir.join(format!("{id}.db"));
        if !db_path.is_file() {
            continue;
        }
        let cwd = parse_workspace_uri(&workspace_uris);
        if let Some(root) = worktree_filter {
            let Some(ref dir) = cwd else {
                continue;
            };
            if !dir.starts_with(root) {
                continue;
            }
        }
        let display_title = if !title.trim().is_empty() {
            first_line_preview(&title, 96)
        } else if !preview.trim().is_empty() {
            first_line_preview(&preview, 96)
        } else {
            id.clone()
        };
        found.push(LocalSession {
            harness: HarnessKind::Antigravity,
            session_id: id,
            source_path: db_path.clone(),
            cwd,
            modified: mtime(&db_path).await,
            title: display_title,
            may_import: None,
        });
    }
    Ok(found)
}

fn parse_workspace_uri(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first = if let Ok(serde_json::Value::Array(items)) = serde_json::from_str(trimmed) {
        items
            .into_iter()
            .find_map(|v| v.as_str().map(str::to_owned))
    } else {
        trimmed
            .split([',', '\n'])
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_owned)
    }?;
    let path_str = first.strip_prefix("file://").unwrap_or(&first);
    let path = PathBuf::from(path_str);
    (!path_str.is_empty()).then_some(path)
}

fn is_title_prompt(text: &str) -> bool {
    const SKIP: &[&str] = &[
        "This session is being continued from a previous conversation",
        "<task-notification",
        "<local-command",
        "<command-name",
        "<command-message",
        "<command-args",
        "# AGENTS.md",
        "<environment_context",
    ];
    let trimmed = text.trim();
    !trimmed.is_empty() && !SKIP.iter().any(|prefix| trimmed.starts_with(prefix))
}

fn first_line_preview(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut out = String::new();
    for (idx, ch) in line.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

async fn read_dir(path: &Path) -> Option<tokio::fs::ReadDir> {
    tokio::fs::read_dir(path).await.ok()
}

async fn entries_next(dir: &mut tokio::fs::ReadDir) -> Option<tokio::fs::DirEntry> {
    dir.next_entry().await.ok().flatten()
}

async fn mtime(path: &Path) -> SystemTime {
    tokio::fs::metadata(path)
        .await
        .and_then(|meta| meta.modified())
        .unwrap_or(UNIX_EPOCH)
}

async fn head_lines(path: &Path, limit: usize) -> Outcome<Vec<String>> {
    let Ok(file) = tokio::fs::File::open(path).await else {
        return Ok(Vec::new());
    };
    let mut reader = BufReader::new(file).take(limit as u64);
    let mut buf = Vec::new();
    let _ = reader.read_to_end(&mut buf).await;
    let text = String::from_utf8_lossy(&buf);
    Ok(text.lines().map(str::to_owned).collect())
}

async fn sha256_file(path: &Path) -> Outcome<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| Failure::transport(format!("{}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|error| Failure::transport(format!("{}: {error}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

async fn git(dir: &Path, args: &[&str]) -> Outcome<std::process::Output> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .await
        .map_err(|error| Failure::transport(format!("git: {error}")))?;
    if !output.status.success() {
        return Err(Failure::problem(
            Exit::Problem,
            format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(output)
}

async fn git_env(dir: &Path, args: &[&OsStr], index: &Path) -> Outcome<std::process::Output> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_INDEX_FILE", index)
        .output()
        .await
        .map_err(|error| Failure::transport(format!("git: {error}")))?;
    if !output.status.success() {
        return Err(Failure::problem(
            Exit::Problem,
            format!(
                "git failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(output)
}

async fn git_text(dir: &Path, args: &[&str]) -> Outcome<String> {
    let output = git(dir, args).await?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    use sqlx::Executor as _;

    /// The real May schema + the machine-change fixture — the same SQL the
    /// daemon's own tests seed, so the dump shape tested here is the one
    /// the restore side accepts.
    const MAY_SCHEMA: &str = include_str!("../daemon/src/harness/may/testdata/may_schema.sql");
    const MAY_SEED: &str =
        include_str!("../daemon/src/harness/may/testdata/machine_change_seed.sql");

    /// Rows the fixture itself lacks: a `cwd` each, an archived session,
    /// and an unprompted one — real RFC3339 timestamps, as May writes.
    const EXTRAS: &str = include_str!("../daemon/src/harness/may/testdata/discovery_extras.sql");
    /// A committed attachment whose stored bytes are gone.
    const GONE_FILE: &str = include_str!("../daemon/src/harness/may/testdata/gone_file_seed.sql");

    /// A scratch `.may/history.db` under `dir`, schema'd and seeded — plus
    /// an archived session, an unprompted one and a `cwd` each, which the
    /// fixture itself does not carry.
    async fn may_scratch_db(dir: &Path) -> PathBuf {
        let db = dir.join(".may").join("history.db");
        std::fs::create_dir_all(db.parent().expect("may dir")).expect("may dir");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&db)
                    .create_if_missing(true),
            )
            .await
            .expect("create the db");
        pool.execute(sqlx::raw_sql(MAY_SCHEMA))
            .await
            .expect("schema");
        pool.execute(sqlx::raw_sql(MAY_SEED)).await.expect("seed");
        pool.execute(sqlx::raw_sql(EXTRAS)).await.expect("extras");
        pool.close().await;
        db
    }

    /// The scratch `.may` home, its `history.db` and the `a.txt` the seed's
    /// attachment names, stored under the unprofiled sessions directory.
    fn may_scratch_files(dir: &Path) -> Vec<u8> {
        let files = dir.join(".may/sessions/old-session/files");
        std::fs::create_dir_all(&files).expect("files dir");
        std::fs::write(files.join("a.txt"), b"stored bytes").expect("a.txt");
        std::fs::write(files.join("unrelated.bin"), b"never carried").expect("unrelated");
        b"stored bytes".to_vec()
    }

    fn may_local(db: &Path, id: &str) -> LocalSession {
        LocalSession {
            harness: HarnessKind::May,
            session_id: id.to_owned(),
            source_path: db.to_owned(),
            cwd: None,
            modified: UNIX_EPOCH,
            title: id.to_owned(),
            may_import: None,
        }
    }

    #[tokio::test]
    async fn may_discovery_lists_only_prompted_sessions() {
        let dir = std::env::temp_dir().join(format!("flyco-may-disc-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let db = may_scratch_db(&dir).await;

        let found = discover_may(&db, None).await.expect("discover");
        let mut ids: Vec<&str> = found.iter().map(|s| s.session_id.as_str()).collect();
        ids.sort_unstable();
        // `empty-session` never prompted; `other-session` has messages
        // but no sessions row — neither is a resumable conversation.
        assert_eq!(ids, ["archived-one", "old-session"]);
        let archived = found
            .iter()
            .find(|s| s.session_id == "archived-one")
            .expect("archived listed");
        assert!(
            archived.title.starts_with("[archived] "),
            "an archived session is marked: {}",
            archived.title
        );

        // The worktree filter keeps only sessions inside the root.
        let filtered = discover_may(&db, Some(Path::new("/w/a")))
            .await
            .expect("filtered");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].session_id, "old-session");

        // A missing database is empty; a broken one is an error, never
        // a silent "none found".
        let gone = dir.join("nope.db");
        assert!(discover_may(&gone, None).await.expect("absent").is_empty());
        std::fs::write(&gone, b"not sqlite").expect("junk");
        assert!(
            discover_may(&gone, None).await.is_err(),
            "a corrupt database surfaces"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn may_payload_carries_the_chosen_session_and_its_file() {
        let dir = std::env::temp_dir().join(format!("flyco-may-dump-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let db = may_scratch_db(&dir).await;
        let stored = may_scratch_files(&dir);

        let dump = may_payload(&may_local(&db, "old-session"))
            .await
            .expect("dump");
        let text = String::from_utf8(dump).expect("the dump is utf8 jsonl");
        let mut kinds = Vec::new();
        let mut roles = Vec::new();
        let mut files = 0;
        let mut watermark_seen = false;
        for line in text.lines() {
            let record: serde_json::Value = serde_json::from_str(line).expect("json line");
            kinds.push(record["type"].as_str().expect("type").to_owned());
            if let Some(role) = record["role"].as_str() {
                roles.push(role.to_owned());
            }
            if record["type"] == "flyco_file" {
                files += 1;
                assert_eq!(record["leaf"], "a.txt");
            }
            if record
                .get("transcript_seq")
                .is_some_and(|seq| !seq.is_null())
            {
                watermark_seen = true;
            }
        }
        // One header, transcript entries, visible messages, the stored
        // file — modes, tasks, hidden_context and the other session's
        // rows never ride the upload.
        assert!(matches!(kinds[0].as_str(), "checkpoint" | "history"));
        for kind in &kinds {
            assert!(
                matches!(
                    kind.as_str(),
                    "checkpoint" | "history" | "entry" | "message" | "flyco_file"
                ),
                "a foreign record rode the dump: {kind}"
            );
        }
        assert_eq!(files, 1, "the referenced stored file rode once");
        assert!(watermark_seen, "the prompt watermark survived");
        for role in &roles {
            assert!(
                matches!(
                    role.as_str(),
                    "user" | "assistant" | "tool" | "recap" | "turn_end"
                ),
                "a private role rode the dump: {role}"
            );
        }
        assert!(!text.contains("hidden_context"));
        assert!(!text.contains("a foreign row"));
        assert!(!text.contains("askUser"), "the private card stayed home");
        assert!(text.contains("same words"));
        // The leaf the attachment names carried its real bytes.
        let file_line = text
            .lines()
            .find(|line| line.contains("\"flyco_file\""))
            .expect("the file record");
        let record: serde_json::Value = serde_json::from_str(file_line).expect("file json");
        let bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            record["data"].as_str().expect("data"),
        )
        .expect("base64");
        assert_eq!(bytes, stored);
        assert_eq!(
            record["sha256"].as_str(),
            Some(hex::encode(Sha256::digest(&stored)).as_str())
        );

        // `other-session` never leaks, and a session the db does not
        // know, a bad name, and a missing stored file all refuse BEFORE
        // anything provisions.
        let sessions = discover_may(&db, None).await.expect("discover");
        for session in &sessions {
            assert!(
                !text.contains(&format!("{}/files/", session.session_id))
                    || session.session_id == "old-session",
                "another session's files leaked"
            );
        }
        assert!(may_payload(&may_local(&db, "never-heard")).await.is_err());
        assert!(may_payload(&may_local(&db, "a/b")).await.is_err());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn may_payload_a_missing_stored_file_fails() {
        let dir = std::env::temp_dir().join(format!("flyco-may-gone-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let db = may_scratch_db(&dir).await;
        // A committed attachment whose stored bytes are gone — the read
        // fails honestly rather than shipping a half conversation.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&db).read_only(false))
            .await
            .expect("open");
        pool.execute(sqlx::raw_sql(GONE_FILE))
            .await
            .expect("seed gone");
        pool.close().await;
        assert!(
            may_payload(&may_local(&db, "gone-file")).await.is_err(),
            "a missing stored file is refused, not skipped"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    /// A tiny HTTP/1.1 fake control plane: records every request and
    /// answers `POST /v1/sessions` with a canned detail, everything else
    /// `204` — except, when `limit_transcript`, the transcript PUT
    /// answering `429` with `Retry-After`.
    async fn fake_api(
        limit_transcript: bool,
    ) -> (
        Api,
        std::sync::Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>>,
    ) {
        const DETAIL: &[u8] = br#"{"id":"57b973e2-d7ac-4a42-b174-5a9263145222","title":"Resumed May session","machine_origin":"user","harness":"may","repos":[{"slug":"owner/repo","branch":"dev","dir":"repo","added_by":"user"}],"state":"provisioning","activity":"idle","created_at_unix":1,"last_active_unix":1,"model":{"model":"gpt-5.6-terra","effort":null},"model_account_id":"7531114e-e46e-40c8-a1ee-f25572d5f370","permission_mode":"default","computer_use":true,"budget":{"limit":5000000,"spent":0,"remaining":5000000,"stage":"ok"},"failure":null}"#;
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let sink = sink.clone();
                tokio::spawn(async move {
                    // One request per connection — the client never
                    // pipelines onto this fake.
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    let limit = loop {
                        let Ok(_) = socket.read_exact(&mut byte).await else {
                            return;
                        };
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            let text = String::from_utf8_lossy(&head);
                            let length = text
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            break length;
                        }
                        if head.len() > 8192 {
                            return;
                        }
                    };
                    let mut body = vec![0u8; limit];
                    if socket.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    let text = String::from_utf8_lossy(&head);
                    let mut parts = text.split(' ');
                    let method = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    sink.lock()
                        .expect("requests")
                        .push((method, path.clone(), body));
                    let body_out;
                    let (status, bytes) = if path == "/v1/sessions" {
                        body_out = format!(
                            "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                            DETAIL.len()
                        );
                        (body_out.as_bytes(), DETAIL)
                    } else if limit_transcript && path.ends_with("/handoff/transcript") {
                        body_out = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 30\r\ncontent-type: application/problem+json\r\ncontent-length: 78\r\n\r\n".to_owned();
                        (body_out.as_bytes(), &b"{\"type\":\"about:blank#budget\",\"title\":\"wait\",\"status\":429,\"detail\":\"slow down\"}"[..])
                    } else {
                        (
                            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n".as_bytes(),
                            &[][..],
                        )
                    };
                    let _ = socket.write_all(status).await;
                    let _ = socket.write_all(bytes).await;
                });
            }
        });
        (
            Api::new(
                format!("http://127.0.0.1:{port}/").parse().expect("url"),
                None,
            ),
            requests,
        )
    }

    /// A `429` mid-upload stops cold: the request is surfaced, and no
    /// archive or manifest call is ever spent on cleanup.
    #[tokio::test]
    async fn a_may_upload_429_never_spends_cleanup() {
        let dir = std::env::temp_dir().join(format!("flyco-may-429-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let db = may_scratch_db(&dir).await;
        let _stored = may_scratch_files(&dir);
        let (api, requests) = fake_api(true).await;
        let spec = SessionSpec {
            repo: vec!["owner/repo".to_owned()],
            budget: Some(flyco_core::Usd::from_dollars(5)),
            model_account_id: Some(flyco_core::ModelAccountId::generate()),
            ..SessionSpec::default()
        };
        let failure = resume_to_cloud(
            &api,
            &may_local(&db, "old-session"),
            None,
            spec,
            None,
            false,
        )
        .await
        .expect_err("the 429 must surface");
        assert!(failure.retry_after.is_some());
        let paths: Vec<String> = requests
            .lock()
            .expect("requests")
            .iter()
            .map(|(_, path, _)| path.clone())
            .collect();
        // The upload reached the transcript PUT, then stopped: nothing
        // archive- or complete-shaped was ever spent on cleanup.
        assert!(
            paths
                .iter()
                .any(|path| path.contains("/handoff/transcript")),
            "the transcript PUT never landed: {paths:?}"
        );
        for path in &paths {
            assert!(!path.contains("archive"), "archive was requested: {path}");
            assert!(
                !path.contains("/handoff/complete"),
                "complete was requested: {path}"
            );
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one wire walk: create body, both uploads, the manifest, then the refusals"
    )]
    async fn a_may_resume_ships_the_dump_and_an_empty_patch() {
        let dir = std::env::temp_dir().join(format!("flyco-may-wire-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let db = may_scratch_db(&dir).await;
        let _stored = may_scratch_files(&dir);
        let (api, requests) = fake_api(false).await;
        let account = flyco_core::ModelAccountId::generate();
        let spec = SessionSpec {
            repo: vec!["owner/repo".to_owned()],
            branch: Some("dev".to_owned()),
            budget: Some(flyco_core::Usd::from_dollars(5)),
            model_account_id: Some(account),
            ..SessionSpec::default()
        };

        let created = resume_to_cloud(
            &api,
            &may_local(&db, "old-session"),
            None,
            spec,
            None,
            false,
        )
        .await
        .expect("the resume provisions");

        let captured = requests.lock().expect("requests").clone();
        // The create carries May, an EMPTY prompt, the bound account and
        // the local id — never the source's cwd, base commit or patch.
        let (_, _, create_body) = captured
            .iter()
            .find(|(method, path, _)| method == "POST" && path == "/v1/sessions")
            .expect("the create landed");
        let create: serde_json::Value = serde_json::from_slice(create_body).expect("create json");
        assert_eq!(create["harness"], "may");
        assert_eq!(create["prompt"], "");
        assert_eq!(
            create["model_account_id"].as_str(),
            Some(account.to_string().as_str())
        );
        assert_eq!(create["repos"][0]["repo"], "owner/repo");
        assert_eq!(create["repos"][0]["branch"], "dev");
        let source = &create["source"];
        assert_eq!(source["kind"], "local_handoff");
        assert_eq!(source["harness"], "may");
        assert_eq!(source["session_id"], "old-session");
        assert_eq!(source["base_commit"], "");
        assert_eq!(source["local_workdir"], "");
        // No workdir, no database — the dump and an empty patch PUT,
        // then the manifest that checks them.
        let (_, _, patch_body) = captured
            .iter()
            .find(|(method, path, _)| method == "PUT" && path.ends_with("/handoff/patch"))
            .expect("the patch PUT");
        assert!(patch_body.is_empty(), "May carries no local patch");
        let (_, _, transcript_body) = captured
            .iter()
            .find(|(method, path, _)| method == "PUT" && path.ends_with("/handoff/transcript"))
            .expect("the transcript PUT");
        assert!(
            transcript_body.starts_with(br#"{"type":"#),
            "the dump, not the database, was uploaded"
        );
        let (_, _, complete_body) = captured
            .iter()
            .find(|(method, path, _)| method == "POST" && path.ends_with("/handoff/complete"))
            .expect("the manifest POST");
        let manifest: serde_json::Value = serde_json::from_slice(complete_body).expect("manifest");
        assert_eq!(
            manifest["transcript_sha256"].as_str(),
            Some(hex::encode(Sha256::digest(transcript_body)).as_str())
        );
        assert_eq!(manifest["transcript_bytes"], transcript_body.len() as u64);
        assert_eq!(manifest["patch_bytes"], 0);
        assert_eq!(
            manifest["patch_sha256"].as_str(),
            Some(hex::encode(Sha256::digest([])).as_str())
        );
        assert_eq!(
            created.summary.id.to_string(),
            "57b973e2-d7ac-4a42-b174-5a9263145222"
        );

        // The refused shapes never reach the wire at all.
        let spec = SessionSpec {
            model_account_id: Some(account),
            repo: vec!["owner/repo".to_owned()],
            budget: Some(flyco_core::Usd::from_dollars(5)),
            ..SessionSpec::default()
        };
        assert!(
            resume_to_cloud(
                &api,
                &may_local(&db, "old-session"),
                None,
                spec.clone(),
                Some("tell it more".to_owned()),
                false,
            )
            .await
            .is_err(),
            "a follow-up message is refused"
        );
        assert!(
            resume_to_cloud(&api, &may_local(&db, "old-session"), None, spec, None, true,)
                .await
                .is_err(),
            "an untracked patch is refused"
        );
        assert!(
            resume_to_cloud(
                &api,
                &may_local(&db, "old-session"),
                None,
                SessionSpec {
                    model_account_id: None,
                    repo: vec!["owner/repo".to_owned()],
                    budget: Some(flyco_core::Usd::from_dollars(5)),
                    ..SessionSpec::default()
                },
                None,
                false,
            )
            .await
            .is_err(),
            "no account is refused"
        );
        assert_eq!(
            requests.lock().expect("requests").len(),
            captured.len(),
            "a refused resume created nothing"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[test]
    fn repo_slug_parses_https_and_ssh() {
        assert_eq!(
            repo_slug("https://github.com/May-Agent/flyco.git").as_deref(),
            Some("May-Agent/flyco")
        );
        assert_eq!(
            repo_slug("git@github.com:May-Agent/flyco.git").as_deref(),
            Some("May-Agent/flyco")
        );
        assert_eq!(
            repo_slug("ssh://git@github.com/May-Agent/flyco").as_deref(),
            Some("May-Agent/flyco")
        );
    }

    #[test]
    fn workspace_uri_handles_json_array_and_plain_uri() {
        assert_eq!(
            parse_workspace_uri(r#"["file:///Users/test/repo"]"#),
            Some(PathBuf::from("/Users/test/repo"))
        );
        assert_eq!(
            parse_workspace_uri("file:///srv/work"),
            Some(PathBuf::from("/srv/work"))
        );
    }

    #[tokio::test]
    async fn devin_single_session_extraction_isolates_only_target_session() {
        let dir =
            std::env::temp_dir().join(format!("flyco-devin-extract-test-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let src = dir.join("sessions.db");
        let dst = dir.join("single.db");
        let _ = tokio::fs::remove_file(&src).await;
        let _ = tokio::fs::remove_file(&dst).await;

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&src)
                    .create_if_missing(true),
            )
            .await
            .expect("create src db");
        sqlx::query("CREATE TABLE refinery_schema_history(version INTEGER PRIMARY KEY, name TEXT)")
            .execute(&pool)
            .await
            .expect("ddl 1");
        sqlx::query(
            "CREATE TABLE sessions(id TEXT PRIMARY KEY, working_directory TEXT NOT NULL, title TEXT, last_activity_at INTEGER NOT NULL, hidden INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .expect("ddl 2");
        sqlx::query(
            "CREATE TABLE message_nodes(row_id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, node_id INTEGER NOT NULL, chat_message TEXT NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("ddl 3");
        sqlx::query("INSERT INTO refinery_schema_history VALUES (1, 'init')")
            .execute(&pool)
            .await
            .expect("seed history");
        sqlx::query("INSERT INTO sessions VALUES ('s-keep', '/w/a', 'Keep me', 200, 0), ('s-drop', '/w/b', 'Drop me', 100, 0)")
            .execute(&pool)
            .await
            .expect("seed sessions");
        sqlx::query("INSERT INTO message_nodes(session_id, node_id, chat_message) VALUES ('s-keep', 1, 'hello'), ('s-drop', 1, 'secret')")
            .execute(&pool)
            .await
            .expect("seed msgs");
        pool.close().await;

        extract_devin_single_session(&src, "s-keep", &dst)
            .await
            .expect("extract");

        let check = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&dst).read_only(true))
            .await
            .expect("open dst");
        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_all(&check)
            .await
            .expect("read sessions");
        assert_eq!(ids, vec!["s-keep".to_owned()]);
        let msgs: Vec<String> = sqlx::query_scalar("SELECT chat_message FROM message_nodes")
            .fetch_all(&check)
            .await
            .expect("read msgs");
        assert_eq!(msgs, vec!["hello".to_owned()]);
        let hist: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM refinery_schema_history")
            .fetch_one(&check)
            .await
            .expect("read hist");
        assert_eq!(hist, 1);
        check.close().await;

        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn a_may_import_ships_the_translated_dump_only() {
        // The foreign transcript lives in a scratch file; what lands on
        // the wire is the translated dump under the synthetic source id —
        // never the raw transcript, a path, or a foreign id.
        let dir = std::env::temp_dir().join(format!("flyco-may-import-{}", std::process::id()));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let file = dir.join("rollout-abc.jsonl");
        tokio::fs::write(
            &file,
            include_str!("../daemon/src/harness/may/testdata/foreign_codex.jsonl"),
        )
        .await
        .expect("transcript");
        let (query, picks) = crate::local_sessions::may_import::candidates(
            may_import::MayImportSource::Codex,
            file.to_str().expect("path").to_owned(),
        )
        .await
        .expect("the path resolves");
        assert!(query.is_empty(), "a path pick clears the filter");
        let pick = picks.into_iter().next().expect("one pick");
        let (api, requests) = fake_api(false).await;
        let account = flyco_core::ModelAccountId::generate();
        let spec = SessionSpec {
            repo: vec!["owner/repo".to_owned()],
            branch: Some("dev".to_owned()),
            budget: Some(flyco_core::Usd::from_dollars(5)),
            model_account_id: Some(account),
            ..SessionSpec::default()
        };

        resume_to_cloud(&api, &pick, None, spec, None, false)
            .await
            .expect("the import provisions");

        let captured = requests.lock().expect("requests").clone();
        let (_, _, create_body) = captured
            .iter()
            .find(|(method, path, _)| method == "POST" && path == "/v1/sessions")
            .expect("the create landed");
        let create: serde_json::Value = serde_json::from_slice(create_body).expect("create json");
        let source = &create["source"];
        assert_eq!(source["kind"], "local_handoff");
        assert_eq!(source["harness"], "may");
        assert_eq!(source["session_id"], "import-codex");
        assert_eq!(source["base_commit"], "");
        assert_eq!(source["local_workdir"], "");
        assert_eq!(create["prompt"], "");
        let body = String::from_utf8_lossy(create_body);
        assert!(
            !body.contains("abc-123") && !body.contains("/tmp/"),
            "no foreign ids or paths in the create"
        );

        let (_, _, patch_body) = captured
            .iter()
            .find(|(method, path, _)| method == "PUT" && path.ends_with("/handoff/patch"))
            .expect("the patch PUT");
        assert_eq!(patch_body.len(), 0);
        let (_, _, transcript_body) = captured
            .iter()
            .find(|(method, path, _)| method == "PUT" && path.ends_with("/handoff/transcript"))
            .expect("the transcript PUT");
        let dump = String::from_utf8(transcript_body.clone()).expect("utf8 dump");
        assert!(
            dump.contains("\"source_session\":\"import-codex\""),
            "the dump's header names the synthetic source"
        );
        for secret in ["abc-123", "private?", "the private answer", "/tmp/project"] {
            assert!(!dump.contains(secret), "{secret} leaked into the dump");
        }
        let (_, _, complete_body) = captured
            .iter()
            .find(|(method, path, _)| method == "POST" && path.ends_with("/handoff/complete"))
            .expect("the manifest POST");
        let manifest: serde_json::Value = serde_json::from_slice(complete_body).expect("manifest");
        assert_eq!(
            manifest["transcript_sha256"].as_str(),
            Some(hex::encode(Sha256::digest(transcript_body)).as_str())
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
