//! Private SSH servers — the session's remote environments, and which
//! of them the attached profile runs on.
//!
//! A `Ssh` read lists the servers May holds and marks the ones the
//! session's own profile attaches; `ChangeSsh` signs the exact sheet
//! reviewed, so a write that was never presented cannot execute. Names
//! and targets are server content — `Debug` names nothing.

use serde::{Deserialize, Serialize};

/// One registered SSH server — what it is called, where it reaches,
/// the platform it reported and whether the profile attaches it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaySshServer {
    /// The server's registered name.
    pub name: String,
    /// SSH target — `user@host[:port]` or `host[:port]`.
    pub target: String,
    /// The platform the server reported on registration.
    pub platform: MaySshPlatform,
    /// Whether the session's profile attaches it.
    pub attached: bool,
}

impl std::fmt::Debug for MaySshServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaySshServer(private)")
    }
}

/// The operating system and architecture a server reported, as
/// `uname -s` and `uname -m` print them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaySshPlatform {
    /// The kernel name (`Linux`, `Darwin`).
    pub os: String,
    /// The machine hardware name (`x86_64`, `arm64`).
    pub arch: String,
}

impl std::fmt::Debug for MaySshPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaySshPlatform(private)")
    }
}

/// The whole SSH sheet — bound to one profile's attachment set.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MaySshSheet {
    /// The exact rows and profile read — signs every write.
    pub revision: String,
    /// The attached session's profile — never a client's choice.
    pub profile: String,
    /// Every registered server, in May's order.
    pub servers: Vec<MaySshServer>,
}

impl std::fmt::Debug for MaySshSheet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaySshSheet(private)")
    }
}

/// A write against the reviewed sheet.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MaySshChange {
    /// Register a new server — name free, target validated, never an
    /// implicit overwrite of an existing name.
    Add {
        /// The server's name.
        name: String,
        /// Its SSH target.
        target: String,
    },
    /// Attach or detach a listed server on the sheet's profile.
    SetAttached {
        /// The listed server's name.
        name: String,
        /// The desired attachment state.
        attached: bool,
    },
    /// Remove a listed server — detaches it from every profile.
    Remove {
        /// The listed server's name.
        name: String,
    },
}

impl std::fmt::Debug for MaySshChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MaySshChange(private)")
    }
}

impl MaySshSheet {
    /// The reply answering a `ChangeSsh`: same profile, a fresh
    /// revision and the change's exact postcondition — an added row
    /// present with its target and platform, a removed row absent,
    /// an attached flag flipped.
    #[must_use]
    pub fn accepts_change(&self, change: &MaySshChange) -> bool {
        match change {
            MaySshChange::Add { name, target } => self
                .servers
                .iter()
                .any(|server| &server.name == name && &server.target == target),
            MaySshChange::SetAttached { name, attached } => self
                .servers
                .iter()
                .any(|server| &server.name == name && server.attached == *attached),
            MaySshChange::Remove { name } => self.servers.iter().all(|server| &server.name != name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, attached: bool) -> MaySshServer {
        MaySshServer {
            name: name.to_owned(),
            target: "ops@host.example:22".to_owned(),
            platform: MaySshPlatform {
                os: "Linux".to_owned(),
                arch: "x86_64".to_owned(),
            },
            attached,
        }
    }

    #[test]
    fn ssh_change_postconditions_must_be_exact() {
        let sheet = MaySshSheet {
            revision: "r2".to_owned(),
            profile: "prof-1".to_owned(),
            servers: vec![server("build", true), server("gpu", false)],
        };
        // Add — the exact name AND target must land.
        assert!(sheet.accepts_change(&MaySshChange::Add {
            name: "build".to_owned(),
            target: "ops@host.example:22".to_owned(),
        }));
        assert!(!sheet.accepts_change(&MaySshChange::Add {
            name: "build".to_owned(),
            target: "elsewhere.example".to_owned(),
        }));
        assert!(!sheet.accepts_change(&MaySshChange::Add {
            name: "edge".to_owned(),
            target: "ops@host.example:22".to_owned(),
        }));
        // Attach — the desired state must be reported on the named row.
        assert!(sheet.accepts_change(&MaySshChange::SetAttached {
            name: "build".to_owned(),
            attached: true,
        }));
        assert!(!sheet.accepts_change(&MaySshChange::SetAttached {
            name: "gpu".to_owned(),
            attached: true,
        }));
        assert!(!sheet.accepts_change(&MaySshChange::SetAttached {
            name: "missing".to_owned(),
            attached: true,
        }));
        // Remove — the name is absent.
        assert!(!sheet.accepts_change(&MaySshChange::Remove {
            name: "build".to_owned(),
        }));
        assert!(sheet.accepts_change(&MaySshChange::Remove {
            name: "gone".to_owned(),
        }));
    }

    /// `accepts` binds the reply to the exact profile and a fresh
    /// revision — a foreign profile or an unchanged sheet never
    /// answers the change.
    #[test]
    fn ssh_reply_must_bind_profile_and_fresh_revision() {
        use crate::may::{MayWorkspaceRequest, MayWorkspaceView};

        let sheet = MaySshSheet {
            revision: "r1".to_owned(),
            profile: "prof-1".to_owned(),
            servers: vec![server("gpu", true)],
        };
        let view = || MayWorkspaceView::Ssh {
            sheet: Box::new(sheet.clone()),
        };
        let request = |revision: &str, profile: &str| MayWorkspaceRequest::ChangeSsh {
            revision: revision.to_owned(),
            profile: profile.to_owned(),
            change: Box::new(MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }),
        };
        // The same revision or a different profile never answers.
        assert!(!request("r1", "prof-1").accepts(&view()));
        assert!(!request("r2", "prof-2").accepts(&view()));
        assert!(request("r2", "prof-1").accepts(&view()));
        // A read view accepts only its own kind.
        assert!(MayWorkspaceRequest::Ssh.accepts(&view()));
    }

    #[test]
    fn ssh_wire_shapes_are_snake_cased_and_typed() {
        let change: MaySshChange = serde_json::from_value(serde_json::json!({
            "kind": "set_attached", "name": "gpu", "attached": true,
        }))
        .expect("set_attached");
        assert_eq!(
            change,
            MaySshChange::SetAttached {
                name: "gpu".to_owned(),
                attached: true,
            }
        );
        // Unknown fields and kinds never deserialize.
        assert!(
            serde_json::from_value::<MaySshChange>(serde_json::json!({
                "kind": "set_attached", "name": "gpu", "attached": true, "extra": 1,
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<MaySshChange>(serde_json::json!({
                "kind": "wipe", "name": "gpu",
            }))
            .is_err()
        );
        let server: MaySshServer =
            serde_json::from_str("{\"name\":\"build\",\"target\":\"h:22\",\"platform\":{\"os\":\"Linux\",\"arch\":\"x86_64\"},\"attached\":true}").expect("server");
        assert!(server.attached);
        // A row missing a field fails closed too.
        assert!(serde_json::from_str::<MaySshServer>("{\"name\":\"build\"}").is_err());
        // `Debug` names nothing.
        assert_eq!(format!("{server:?}"), "MaySshServer(private)");
    }
}
