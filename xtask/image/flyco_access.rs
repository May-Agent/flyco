//! Compiled inside the pinned may-client. No second daemon or session.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, ensure};
use rustix::fs::{Mode, OFlags, mkdirat, openat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::issue::repository_identity;
use crate::trust::{self, RepoKind, TrustLevel};
use crate::workspace::{Permission, WorkspaceConfig};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    scope: String,
    profile: Option<String>,
    root: PathBuf,
    repo: Option<String>,
    change: Option<Change>,
}

#[derive(Deserialize)]
struct Change {
    revision: String,
    level: String,
}

#[derive(Serialize)]
struct Sheet {
    revision: String,
    forge: Option<String>,
    level: &'static str,
    choices: Vec<&'static str>,
    writable: bool,
    inherited: bool,
    saved: bool,
}

/// Read one request before normal CLI parsing, tracing or daemon startup.
/// Do not print errors: Git and TOML errors can contain credentials.
pub fn run() -> Result<ExitCode> {
    let request: Request = serde_json::from_reader(io::stdin().lock())?;
    let home = PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("no home"))?);
    let sheet = execute(&request, &home)?;
    serde_json::to_writer(io::stdout().lock(), &sheet)?;
    Ok(ExitCode::SUCCESS)
}

fn leaf(value: &str) -> bool {
    let mut parts = Path::new(value).components();
    matches!(parts.next(), Some(Component::Normal(name)) if name == value) && parts.next().is_none()
}

fn profile_dir(home: &Path, profile: Option<&str>, create: bool) -> Result<Option<File>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = File::open(home)?;
    let mut parts = vec![".may"];
    if let Some(id) = profile {
        ensure!(leaf(id));
        parts.extend(["profiles", id]);
    }
    for part in parts {
        dir = match openat(&dir, part, flags, Mode::empty()) {
            Ok(fd) => fd.into(),
            Err(rustix::io::Errno::NOENT) if !create => return Ok(None),
            Err(rustix::io::Errno::NOENT) => {
                mkdirat(&dir, part, Mode::RWXU)?;
                openat(&dir, part, flags, Mode::empty())?.into()
            }
            Err(error) => return Err(error.into()),
        };
    }
    Ok(Some(dir))
}

const CONFIG: &str = "workspace.toml";

fn source(dir: Option<&File>) -> Result<Option<Vec<u8>>> {
    let Some(dir) = dir else { return Ok(None) };
    let file: File = match openat(
        dir,
        CONFIG,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd.into(),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.nlink() == 1);
    // Same body bound as the socket client.
    let limit = 4 * 1024 * 1024;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit);
    Ok(Some(bytes))
}

struct Target {
    path: PathBuf,
    kind: Option<RepoKind>,
    revision: String,
}

impl Target {
    fn resolve(request: &Request, bytes: Option<&[u8]>) -> Result<Self> {
        let root = request.root.canonicalize()?;
        ensure!(request.root.is_absolute() && !request.root.symlink_metadata()?.is_symlink());
        let path = match &request.repo {
            Some(name) => {
                ensure!(leaf(name));
                let path = root.join(name);
                ensure!(path.canonicalize()? == path);
                path
            }
            None => root,
        };
        let meta = path.metadata()?;
        ensure!(meta.is_dir());
        let git = crate::repo_search::worktree_root(&path);
        let marker = path.join(".git");
        let marker_meta = match marker.symlink_metadata() {
            Ok(meta) => {
                ensure!(!meta.is_symlink());
                Some((meta.dev(), meta.ino()))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        // A parent checkout is outside the workspace. A missing registered
        // checkout must not turn into a writable ordinary directory.
        let kind = if let Some(worktree) = git {
            ensure!(worktree == path);
            Some(trust::repo_kind(&path))
        } else {
            ensure!(request.repo.is_none() && marker_meta.is_none());
            None
        };
        let identity = repository_identity(&path)?;
        let git_meta = identity.metadata()?;
        let remote = kind.as_ref().and_then(|_| trust::remote_url(&path));
        let binding = serde_json::to_vec(&(
            &request.scope,
            &request.profile,
            &request.repo,
            &path,
            meta.dev(),
            meta.ino(),
            marker_meta,
            git_meta.dev(),
            git_meta.ino(),
            identity,
            remote,
            bytes.is_some(),
        ))?;
        let mut hash = Sha256::new();
        hash.update(binding);
        hash.update(bytes.unwrap_or_default());
        Ok(Self {
            path,
            kind,
            revision: hex::encode(hash.finalize()),
        })
    }

    fn sheet(&self, config: &WorkspaceConfig) -> Result<Sheet> {
        let writable = config.has_write_access(&self.path);
        let inherited = config.workdirs.iter().any(|d| {
            d.path != self.path
                && self.path.starts_with(&d.path)
                && d.permission == Permission::ReadWrite
        });
        let (level, saved, forge, choices) = if let Some(kind) = &self.kind {
            let identity = repository_identity(&self.path)?;
            let saved = trust::persisted_for(config, &identity).is_some();
            let level = trust::effective_for(config, &identity).as_str();
            let forge = match kind {
                RepoKind::Forge { repo } => Some(repo.host_and_path()),
                RepoKind::Git => None,
            };
            let options = trust::question_for(kind, &self.path);
            let choices = options.questions[0]
                .option
                .iter()
                .map(|option| {
                    trust::option_level(option)
                        .map(TrustLevel::as_str)
                        .ok_or_else(|| anyhow::anyhow!("unknown choice"))
                })
                .collect::<Result<Vec<_>>>()?;
            (level, saved, forge, choices)
        } else {
            let saved = config.workdirs.iter().any(|d| d.path == self.path);
            let level = if writable { "read-write" } else { "read-only" };
            let choices = if inherited {
                vec!["read-write"]
            } else {
                vec!["read-only", "read-write"]
            };
            (level, saved, None, choices)
        };
        Ok(Sheet {
            revision: self.revision.clone(),
            level,
            saved,
            forge,
            choices,
            writable,
            inherited,
        })
    }
}

fn execute(request: &Request, home: &Path) -> Result<Sheet> {
    let dir = profile_dir(home, request.profile.as_deref(), false)?;
    let before = source(dir.as_ref())?;
    let target = Target::resolve(request, before.as_deref())?;
    // May's persist() writes its argument in place. Give it an isolated
    // copy and commit only a validated readback, never a path under HOME.
    let mut scratch = tempfile::NamedTempFile::new()?;
    scratch.write_all(before.as_deref().unwrap_or_default())?;
    let path = scratch.path();
    let mut config = WorkspaceConfig::load(path)?;
    let sheet = target.sheet(&config)?;
    let Some(change) = &request.change else {
        return Ok(sheet);
    };
    ensure!(change.revision == sheet.revision && sheet.choices.contains(&change.level.as_str()));
    ensure!(!sheet.saved || sheet.level != change.level);
    if let Some(kind) = &target.kind {
        let level =
            TrustLevel::parse(&change.level).ok_or_else(|| anyhow::anyhow!("invalid level"))?;
        trust::persist(path, &target.path, Some(kind), level)?;
    } else {
        let permission = if change.level == "read-write" {
            Permission::ReadWrite
        } else {
            Permission::ReadOnly
        };
        config.record_workdir(
            target.path.clone(),
            permission,
            Some("launch directory".to_owned()),
        );
        config.save(path)?;
    }
    let after = fs::read(path)?;
    let next = Target::resolve(request, Some(&after))?.sheet(&WorkspaceConfig::load(path)?)?;
    ensure!(next.saved && next.level == change.level);
    let parent = profile_dir(home, request.profile.as_deref(), true)?
        .ok_or_else(|| anyhow::anyhow!("no profile"))?;
    let staged = tempfile::Builder::new()
        .prefix(".workspace-")
        .tempfile_in(home)?;
    let mut file = staged.as_file();
    file.write_all(&after)?;
    file.sync_all()?;
    let current = source(Some(&parent))?;
    ensure!(Target::resolve(request, current.as_deref())?.revision == sheet.revision);
    rustix::fs::renameat(rustix::fs::CWD, staged.path(), &parent, CONFIG)?;
    ensure!(source(Some(&parent))?.as_deref() == Some(after.as_slice()));
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn request(home: &Path) -> Request {
        let root = home.join("work");
        fs::create_dir(&root).unwrap();
        Request {
            scope: "open-one".into(),
            profile: Some("active".into()),
            root,
            repo: None,
            change: None,
        }
    }

    fn change(sheet: &Sheet, level: &str) -> Option<Change> {
        Some(Change {
            revision: sheet.revision.clone(),
            level: level.into(),
        })
    }

    #[test]
    fn directory_grants_are_profile_bound_and_never_follow_links() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let mut req = request(home);
        let first = execute(&req, home).unwrap();
        assert_eq!(first.level, "read-only");
        assert!(!first.saved && !home.join(".may").exists());
        req.change = change(&first, "read-write");
        req.profile = Some("other".into());
        assert!(execute(&req, home).is_err());
        req.profile = Some("active".into());
        let grant = execute(&req, home).unwrap();
        assert!(grant.writable && grant.saved);
        assert!(execute(&req, home).is_err());
        let file = home.join(".may/profiles/active/workspace.toml");
        assert!(
            WorkspaceConfig::load(&file)
                .unwrap()
                .has_write_access(&req.root)
        );
        assert!(!home.join(".may/workspace.toml").exists());
        req.change = change(&grant, "read-only");
        assert!(!execute(&req, home).unwrap().writable);
        fs::rename(&file, home.join("real")).unwrap();
        symlink(home.join("real"), &file).unwrap();
        req.change = None;
        assert!(execute(&req, home).is_err());
    }

    #[test]
    fn trust_uses_mays_backend_screening_and_direct_grant_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let mut req = request(home);
        req.repo = Some("project".into());
        let project = req.root.join("project");
        let repo = git2::Repository::init(&project).unwrap();
        let local = execute(&req, home).unwrap();
        assert_eq!(local.choices, ["local-branch", "local"]);
        req.change = change(&local, "full");
        assert!(execute(&req, home).is_err());
        repo.remote(
            "origin",
            "https://user:secret@github.com/example/project.git",
        )
        .unwrap();
        req.change = change(&local, "local");
        assert!(execute(&req, home).is_err());
        req.change = None;
        let forge = execute(&req, home).unwrap();
        assert_eq!(forge.forge.as_deref(), Some("github.com/example/project"));
        assert!(!serde_json::to_string(&forge).unwrap().contains("secret"));
        req.change = change(&forge, "prs-only");
        let screened = execute(&req, home).unwrap();
        let path = home.join(".may/profiles/active/workspace.toml");
        let mut config = WorkspaceConfig::load(&path).unwrap();
        assert_eq!(config.projects[0].pr.screen, Some(true));
        config.projects[0].checks = Some("cargo test".into());
        config.projects[0].pr.require_review = Some(true);
        config.save(&path).unwrap();
        req.change = change(&screened, "local");
        assert!(execute(&req, home).is_err());
        req.change = None;
        let fresh = execute(&req, home).unwrap();
        req.change = change(&fresh, "local");
        let direct = execute(&req, home).unwrap();
        assert!(direct.writable);
        req.change = change(&direct, "full");
        let full = execute(&req, home).unwrap();
        assert!(!full.writable);
        let config = WorkspaceConfig::load(&path).unwrap();
        assert_eq!(config.projects[0].checks.as_deref(), Some("cargo test"));
        assert_eq!(config.projects[0].pr.require_review, Some(true));
        assert!(config.projects[0].issues.repository().is_some());
        assert_eq!(config.projects[0].pr.screen, None);
    }

    #[test]
    fn inherited_writes_and_replaced_checkouts_are_not_mistaken_for_local_grants() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let mut req = request(home);
        let first = execute(&req, home).unwrap();
        req.change = change(&first, "read-write");
        execute(&req, home).unwrap();
        req.change = None;
        req.repo = Some("project".into());
        let path = req.root.join("project");
        git2::Repository::init(&path).unwrap();
        let inherited = execute(&req, home).unwrap();
        assert!(inherited.writable && inherited.inherited);
        req.change = change(&inherited, "local");
        fs::rename(path.join(".git"), home.join("old-git")).unwrap();
        git2::Repository::init(&path).unwrap();
        assert!(execute(&req, home).is_err());
        req.change = None;
        req.change = change(&execute(&req, home).unwrap(), "local");
        fs::rename(&path, home.join("previous")).unwrap();
        git2::Repository::init(&path).unwrap();
        assert!(execute(&req, home).is_err());
        req.change = None;
        req.repo = Some("link".into());
        symlink(home.join("previous"), req.root.join("link")).unwrap();
        assert!(execute(&req, home).is_err());
    }
}
