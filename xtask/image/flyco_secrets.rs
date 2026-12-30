//! Private, single-shot keychain management for Flyco. Values stay inside
//! the native store and the stdin request; stdout carries only the listing.

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{SecretError, SecretScope, SecretStore};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    session: String,
    binding: String,
    change: Option<Change>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    SaveSecret {
        revision: String,
        target: Entry,
        replace: bool,
        value: String,
    },
    RemoveSecret {
        revision: String,
        target: Entry,
    },
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Entry {
    scope: SecretScope,
    name: String,
}

#[derive(Serialize)]
struct Listing {
    revision: String,
    entries: Vec<Entry>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Reply {
    Secrets(Listing),
    Changed,
    Unavailable,
}

/// Invoked before May's normal CLI and logging setup.
pub fn run() -> ExitCode {
    let Some(home) = std::env::var_os("HOME") else {
        return ExitCode::FAILURE;
    };
    let Ok(request) = serde_json::from_reader(io::stdin().lock()) else {
        return ExitCode::FAILURE;
    };
    let store = SecretStore::new(&Path::new(&home).join(".may"));
    let reply = execute(&store, request).unwrap_or(Reply::Unavailable);
    if serde_json::to_writer(io::stdout().lock(), &reply).is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn check_index(store: &SecretStore) -> Result<(), SecretError> {
    let parent = store
        .index_path
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    if !parent.symlink_metadata()?.is_dir() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
    }
    match store.index_path.symlink_metadata() {
        Ok(meta) if meta.is_file() && meta.nlink() == 1 => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
    }
}

fn listing(store: &SecretStore, request: &Request) -> Result<Listing, SecretError> {
    check_index(store)?;
    let mut index = store.index()?;
    let mut entries = Vec::new();
    // The per-open binding stays on the machine. A replacement invalidates
    // other open forms even when it didn't change the names index.
    let mut hash = Sha256::new();
    hash.update(request.binding.as_bytes());
    for (scope, session, names) in [
        (
            SecretScope::Session,
            Some(request.session.as_str()),
            index.sessions.remove(&request.session).unwrap_or_default(),
        ),
        (SecretScope::Global, None, index.names),
    ] {
        for name in names {
            SecretStore::validate_name(&name)?;
            let account = SecretStore::account(session, &name);
            // Like SecretStore::read_all, omit expired credentials but
            // propagate keychain errors instead of treating them as absence.
            let Some(value) = store.read_credential(&account)? else {
                continue;
            };
            hash.update((account.len() as u64).to_be_bytes());
            hash.update(account.as_bytes());
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value.as_bytes());
            entries.push(Entry { scope, name });
        }
    }
    Ok(Listing {
        revision: hex::encode(hash.finalize()),
        entries,
    })
}

fn execute(store: &SecretStore, request: Request) -> Result<Reply, SecretError> {
    let before = listing(store, &request)?;
    let Some(change) = &request.change else {
        return Ok(Reply::Secrets(before));
    };
    let (revision, target) = match change {
        Change::SaveSecret {
            revision, target, ..
        }
        | Change::RemoveSecret { revision, target } => (revision, target),
    };
    SecretStore::validate_name(&target.name)?;
    if revision != &before.revision {
        return Ok(Reply::Changed);
    }
    let own = (target.scope == SecretScope::Session).then_some(request.session.as_str());
    let account = SecretStore::account(own, &target.name);
    let exists = before.entries.contains(target);
    match change {
        Change::SaveSecret { replace, value, .. } => {
            let current = store.read_credential(&account)?;
            if value.is_empty()
                || value.contains('\0')
                || *replace != exists
                || current.is_some() != exists
            {
                return Ok(Reply::Changed);
            }
            if current.as_ref() == Some(value) {
                return Ok(Reply::Secrets(before));
            }
            store.set_scoped(target.scope, &request.session, &target.name, value)?;
            if store.read_credential(&account)?.as_ref() != Some(value) {
                return Ok(Reply::Unavailable);
            }
        }
        Change::RemoveSecret { .. } => {
            if !exists {
                return Ok(Reply::Changed);
            }
            if let Some(session) = own {
                // May's public remove_session clears every name. Use the
                // same primitives, restricted to this one indexed account.
                let mut index = store.index()?;
                let Some(names) = index.sessions.get_mut(session) else {
                    return Ok(Reply::Changed);
                };
                if !names.contains(&target.name) || !store.delete_credential(&account)? {
                    return Ok(Reply::Changed);
                }
                names.retain(|name| name != &target.name);
                if names.is_empty() {
                    index.sessions.remove(session);
                }
                store.write_index(&index)?;
            } else if !store.remove(&target.name)? {
                return Ok(Reply::Changed);
            }
            if store.read_credential(&account)?.is_some() {
                return Ok(Reply::Unavailable);
            }
        }
    }
    let after = listing(store, &request)?;
    if after.entries.contains(target) != matches!(change, Change::SaveSecret { .. }) {
        return Ok(Reply::Unavailable);
    }
    Ok(Reply::Secrets(after))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn request(change: Option<Change>) -> Request {
        Request {
            session: "current".into(),
            binding: "this-open".into(),
            change,
        }
    }

    fn target(scope: SecretScope) -> Entry {
        Entry {
            scope,
            name: "TOKEN".into(),
        }
    }

    fn read(store: &SecretStore, change: Option<Change>) -> Listing {
        let Reply::Secrets(list) = execute(store, request(change)).unwrap() else {
            panic!("expected listing")
        };
        list
    }

    #[test]
    fn scopes_and_single_key_removal_match_the_live_environment() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::in_memory(dir.path());
        store
            .set_scoped(SecretScope::Session, "other", "FOREIGN", "hidden")
            .unwrap();
        store
            .set_scoped(SecretScope::Session, "current", "KEEP", "retained")
            .unwrap();
        let mut list = read(&store, None);
        for (scope, value) in [
            (SecretScope::Global, "global-value"),
            (SecretScope::Session, "local-value"),
        ] {
            list = read(
                &store,
                Some(Change::SaveSecret {
                    revision: list.revision,
                    target: target(scope),
                    replace: false,
                    value: value.into(),
                }),
            );
        }
        let wire = serde_json::to_string(&list).unwrap();
        for private in [
            "FOREIGN",
            "hidden",
            "retained",
            "global-value",
            "local-value",
            "this-open",
        ] {
            assert!(!wire.contains(private));
        }
        assert_eq!(store.session_env("current").unwrap().len(), 2);
        assert!(
            store
                .session_env("current")
                .unwrap()
                .contains(&("TOKEN".into(), "local-value".into()))
        );
        let next = read(
            &store,
            Some(Change::RemoveSecret {
                revision: list.revision,
                target: target(SecretScope::Session),
            }),
        );
        assert!(
            store
                .session_env("current")
                .unwrap()
                .contains(&("TOKEN".into(), "global-value".into()))
        );
        assert_eq!(
            store.session_values("current").unwrap(),
            [("KEEP".into(), "retained".into())]
        );
        assert_eq!(
            store.session_values("other").unwrap(),
            [("FOREIGN".into(), "hidden".into())]
        );
        read(
            &store,
            Some(Change::RemoveSecret {
                revision: next.revision,
                target: target(SecretScope::Global),
            }),
        );
        assert!(store.get("TOKEN").unwrap().is_none());
    }

    #[test]
    fn stale_or_unconfirmed_replacements_never_change_a_value() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::in_memory(dir.path());
        store.set("TOKEN", "first").unwrap();
        let first = read(&store, None);
        let save = |replace| {
            Some(Change::SaveSecret {
                revision: first.revision.clone(),
                target: target(SecretScope::Global),
                replace,
                value: "next".into(),
            })
        };
        assert!(matches!(
            execute(&store, request(save(false))),
            Ok(Reply::Changed)
        ));
        let mut reopened = request(save(true));
        reopened.binding = "another-open".into();
        assert!(matches!(execute(&store, reopened), Ok(Reply::Changed)));
        assert_eq!(store.get("TOKEN").unwrap().as_deref(), Some("first"));
        read(&store, save(true));
        assert!(matches!(
            execute(&store, request(save(true))),
            Ok(Reply::Changed)
        ));
        assert_eq!(store.get("TOKEN").unwrap().as_deref(), Some("next"));
    }

    #[test]
    fn expired_credentials_can_be_restored_but_linked_indexes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::in_memory(dir.path());
        store.set("TOKEN", "original").unwrap();
        store.delete_credential("TOKEN").unwrap();
        let expired = read(&store, None);
        assert!(expired.entries.is_empty());
        let restored = read(
            &store,
            Some(Change::SaveSecret {
                revision: expired.revision,
                target: target(SecretScope::Global),
                replace: false,
                value: "fresh".into(),
            }),
        );
        assert_eq!(restored.entries.len(), 1);
        assert_eq!(store.get("TOKEN").unwrap().as_deref(), Some("fresh"));
        let file = dir.path().join("real");
        std::fs::rename(&store.index_path, &file).unwrap();
        symlink(&file, &store.index_path).unwrap();
        assert!(execute(&store, request(None)).is_err());
    }
}
