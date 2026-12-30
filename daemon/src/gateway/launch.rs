//! What turns a `[gateway]` selection into a running listener and into
//! the isolated paths, environment, and provider tables the selected
//! harness reads instead of a native credential.
//!
//! `start_for` runs between [`conversation_to_continue`] and checkout:
//! Claude's handoff materialization reads the isolation this installs, so
//! the rewrite has to land before the transcript tree is laid down. The
//! returned [`Gateway`] is held for the session's life; dropping it stops
//! the listener.
//!
//! A config without `[gateway]` runs its native tables unchanged. With
//! one, the driver the selection names must be the one configured — both
//! were rendered from the same choice, so a mismatch is a provisioning
//! bug or a tampered file, never a reason to reach for a login.

use std::collections::BTreeMap;
use std::path::PathBuf;

use flyco_core::{DriverKind, GatewayHarness, ModelChoice, PermissionMode};
use flyco_provider::flycod;

use crate::config::{
    AcpConfig, AcpFile, AcpMode, ClaudeAuth, DaemonConfig, GatewayConfig, InProcessAgent,
    Isolation, MayGateway,
};
use crate::control::rest::HttpControlApi;

use super::{Gateway, GatewayError};

/// A selection that names a driver the config does not run, or a setting
/// the driver requires and does not have. The message states which table
/// the selection and the config disagree about.
fn config_error(reason: impl Into<String>) -> GatewayError {
    GatewayError::Config(reason.into())
}

/// Binds `config`'s `[gateway]` selection to a live [`Gateway`].
///
/// `api` is the daemon's session-scoped control-plane client, the only
/// path a model-access grant ever arrives over; a session on a linked
/// account with no control plane cannot be given one, so that
/// combination is refused rather than driven.
///
/// # Errors
///
/// Returns [`GatewayError::Config`] when the selection names a driver the
/// config does not run or a setting it needs is missing, and
/// [`GatewayError::Bind`]/[`GatewayError::Address`] when the listener
/// cannot start.
pub async fn start_for(
    config: &mut DaemonConfig,
    api: Option<&HttpControlApi>,
) -> Result<Option<Gateway>, GatewayError> {
    let Some(selection) = config.gateway.clone() else {
        // No `[gateway]` — a managed `ChatGPT` session still gets a
        // listener: the refresh-only one its Codex renewer calls.
        return managed(config, api).await;
    };
    let api =
        api.ok_or_else(|| config_error("a session on a model gateway requires a control plane"))?;

    let model = model_of(config, &selection)?;
    // The bound account's catalog is the gateway's May scope: May's own
    // model switching asks the gateway for any of these; every other
    // gateway answers for `model.model` alone.
    let may_models =
        (selection.harness == Some(GatewayHarness::May)).then(|| selection.provider.models());
    #[cfg(test)]
    let gateway = match &selection.upstream {
        // A test seam only — `upstream` exists under `cfg(test)`, so no
        // file names it; production always takes the fixed vendor
        // upstream below.
        Some(upstream) => {
            Gateway::with_upstream(
                api.clone(),
                config.session,
                selection.provider,
                model.clone(),
                may_models.clone(),
                upstream.clone(),
            )
            .await?
        }
        None => {
            Gateway::start(
                api.clone(),
                config.session,
                selection.provider,
                model.clone(),
                may_models.clone(),
            )
            .await?
        }
    };
    #[cfg(not(test))]
    let gateway = Gateway::start(
        api.clone(),
        config.session,
        selection.provider,
        model.clone(),
        may_models,
    )
    .await?;
    wire(config, &selection, &gateway, &model.model)?;
    Ok(Some(gateway))
}

/// Binds a managed `ChatGPT` session's refresh listener and wires Codex's
/// own renewer to it.
///
/// `[acp.managed_chatgpt]` carries the identity set and grant version;
/// this writes the `auth.json` they belong in with a session-local
/// capability standing in for the vendor's refresh token, and points
/// `CODEX_REFRESH_TOKEN_URL_OVERRIDE` — on the agent's environment and
/// its TUI's alike, so `codex` refreshes through the same route however
/// it is driven — at the listener. The vendor's single-use refresh token
/// stays in the control plane; the session never holds it.
///
/// # Errors
///
/// Returns [`GatewayError::Config`] when managed material lands on a
/// driver that is not Codex or no control plane exists to renew through,
/// and [`GatewayError::Bind`]/[`GatewayError::Address`] when the listener
/// cannot start.
async fn managed(
    config: &mut DaemonConfig,
    api: Option<&HttpControlApi>,
) -> Result<Option<Gateway>, GatewayError> {
    let Some(managed) = config
        .acp
        .as_ref()
        .and_then(|acp| acp.managed_chatgpt.clone())
    else {
        return Ok(None);
    };
    let api =
        api.ok_or_else(|| config_error("a managed ChatGPT session requires a control plane"))?;
    let acp = config.acp.as_mut().expect("read above");
    if acp.in_process != Some(InProcessAgent::Codex) {
        return Err(config_error(
            "managed ChatGPT material belongs to the codex driver",
        ));
    }

    let capability = uuid::Uuid::new_v4().to_string();
    let gateway = Gateway::managed(api.clone(), managed.clone(), capability.clone()).await?;
    let override_url = format!("{}/oauth/token", gateway.origin());
    acp.env.insert(
        "CODEX_REFRESH_TOKEN_URL_OVERRIDE".to_owned(),
        override_url.clone(),
    );
    if let Some(tui) = acp.tui.as_mut() {
        tui.env
            .insert("CODEX_REFRESH_TOKEN_URL_OVERRIDE".to_owned(), override_url);
    }
    acp.files.push(AcpFile {
        path: PathBuf::from(flycod::CODEX_HOME).join("auth.json"),
        contents: flycod::managed_codex_auth_json(
            &flycod::ManagedChatGpt {
                id_token: &managed.id_token,
                access_token: &managed.access_token,
                account_id: &managed.account_id,
                version: &managed.version,
            },
            &capability,
        ),
    });
    Ok(Some(gateway))
}

/// The model the selection runs, read from the table of the driver it
/// names — after that table has been checked against it.
///
/// A gateway session's effort is enforced centrally on every request, so
/// the read also clears the harness-side option the provisioner rendered:
/// an agent that tried to set its own level would ask the vendor for a
/// reasoning mode the selection never chose.
fn model_of(
    config: &mut DaemonConfig,
    selection: &GatewayConfig,
) -> Result<ModelChoice, GatewayError> {
    let mismatch = |expected: &'static str| {
        config_error(format!(
            "the [gateway] harness is {expected} but the configured driver is not"
        ))
    };
    let missing_model = |table: &'static str| {
        config_error(format!("a gateway session requires a model in {table}"))
    };
    match selection.harness {
        Some(GatewayHarness::ClaudeCode) => {
            if config.harness != DriverKind::ClaudeCode {
                return Err(mismatch("claude_code"));
            }
            let claude = config
                .claude
                .as_mut()
                .ok_or_else(|| mismatch("claude_code"))?;
            // The provisioner renders the gateway session's Claude table
            // credential-free on purpose: the listener is its auth.
            if !matches!(claude.auth, ClaudeAuth::Inherit) {
                return Err(config_error(
                    "a claude gateway session carries no credential to inject",
                ));
            }
            Ok(ModelChoice {
                model: claude
                    .model
                    .clone()
                    .ok_or_else(|| missing_model("[claude]"))?,
                effort: claude.effort.take(),
            })
        }
        Some(GatewayHarness::Codex) => {
            if config.harness != DriverKind::Acp {
                return Err(mismatch("codex"));
            }
            let acp = config.acp.as_mut().ok_or_else(|| mismatch("codex"))?;
            if acp.in_process != Some(InProcessAgent::Codex) {
                return Err(mismatch("codex"));
            }
            Ok(ModelChoice {
                model: acp.model.clone().ok_or_else(|| missing_model("[acp]"))?,
                effort: acp.effort.take(),
            })
        }
        Some(GatewayHarness::Pi) => {
            if config.harness != DriverKind::Acp {
                return Err(mismatch("pi"));
            }
            let acp = config.acp.as_mut().ok_or_else(|| mismatch("pi"))?;
            if acp.agent != "pi" {
                return Err(mismatch("pi"));
            }
            // Pi's approval surface is agent-controlled: the default mode
            // is the only one the selection may ask for.
            if acp.permission_mode != PermissionMode::Default {
                return Err(config_error(
                    "a pi gateway session runs only under the default permission mode",
                ));
            }
            Ok(ModelChoice {
                model: acp.model.clone().ok_or_else(|| missing_model("[acp]"))?,
                effort: acp.effort.take(),
            })
        }
        Some(GatewayHarness::May) => {
            if config.harness != DriverKind::May {
                return Err(mismatch("may"));
            }
            let may = config.may.as_mut().ok_or_else(|| mismatch("may"))?;
            // May's effort is a session field, not a central gateway
            // injection: the daemon applies it through the session PATCH
            // so companion roles can run at their own levels — leave
            // `may.effort` in place for the harness to read.
            Ok(ModelChoice {
                model: may.model.clone().ok_or_else(|| missing_model("[may]"))?,
                effort: None,
            })
        }
        // The operator's generic external `[acp]` configuration: only an
        // external agent with no native login may run on the gateway.
        None => {
            if config.harness != DriverKind::Acp {
                return Err(config_error(
                    "a gateway selection without a harness requires the acp driver",
                ));
            }
            let acp = config
                .acp
                .as_mut()
                .ok_or_else(|| config_error("a gateway session requires an [acp] table"))?;
            if acp.in_process.is_some() || acp.auth_method.is_some() {
                return Err(config_error(
                    "a gateway selection without a harness only runs an external agent — \
                     no in-process driver and no native auth method",
                ));
            }
            Ok(ModelChoice {
                model: acp.model.clone().ok_or_else(|| missing_model("[acp]"))?,
                effort: acp.effort.clone(),
            })
        }
    }
}

/// Points the selected harness's tables at the running listener. Runs
/// after [`Gateway::start`], so every value written here — the origin,
/// the local key — belongs to a listener that already exists.
fn wire(
    config: &mut DaemonConfig,
    selection: &GatewayConfig,
    gateway: &Gateway,
    model: &str,
) -> Result<(), GatewayError> {
    match selection.harness {
        Some(GatewayHarness::ClaudeCode) => {
            let claude = config.claude.as_mut().expect("validated above");
            claude.auth = ClaudeAuth::Gateway {
                origin: gateway.origin(),
                key: gateway.key().to_owned(),
                isolation: Isolation {
                    config_dir: PathBuf::from(flycod::CLAUDE_CONFIG_DIR),
                    project_dir_name: flycod::CLAUDE_PROJECT_DIR_NAME.to_owned(),
                },
            };
        }
        Some(GatewayHarness::Codex) => {
            let acp = config.acp.as_mut().expect("validated above");
            merge_codex_config(acp, gateway, model)?;
            acp.env
                .insert("FLYCO_MODEL_KEY".to_owned(), gateway.key().to_owned());
        }
        Some(GatewayHarness::Pi) => {
            let acp = config.acp.as_mut().expect("validated above");
            // `pi-acp` resolves provider/model selectors — the gateway's
            // private `flyco` provider is the only one it may see.
            acp.model = Some(format!("flyco/{model}"));
            // The adapter does not forward MCP servers; the registry it
            // reads is a file the driver writes.
            acp.mcp_via_files = true;
            acp.tui = Some(crate::config::AcpTui {
                program: flyco_provider::flycod::PI_BIN.into(),
                args: Vec::new(),
                resume_args: vec!["--continue".to_owned()],
                env: BTreeMap::new(),
            });
            acp.modes
                .insert(PermissionMode::Default, AcpMode::default());
            acp.env.extend([
                ("FLYCO_MODEL_KEY".to_owned(), gateway.key().to_owned()),
                ("PI_SKIP_VERSION_CHECK".to_owned(), "1".to_owned()),
                ("PI_ACP_PI_COMMAND".to_owned(), flycod::PI_BIN.to_owned()),
                (
                    "PI_CODING_AGENT_DIR".to_owned(),
                    flycod::PI_AGENT_DIR.to_owned(),
                ),
            ]);
            acp.files.extend(pi_files(model, &gateway.origin()));
        }
        Some(GatewayHarness::May) => {
            let may = config.may.as_mut().expect("validated above");
            // The session's startup state lands before the session can
            // connect — a raised budget later flips the same sender.
            gateway.paused.send_replace(may.budget_paused);
            may.gateway = Some(MayGateway {
                origin: gateway.origin(),
                key: gateway.key().to_owned(),
                home: PathBuf::from(flycod::MAY_HOME),
                provider: selection.provider,
                paused: gateway.paused.clone(),
            });
        }
        None => {
            let acp = config.acp.as_mut().expect("validated above");
            // The standard pairs of both API families, so whichever the
            // external agent speaks it finds one endpoint and one key.
            acp.env.extend([
                (
                    "OPENAI_BASE_URL".to_owned(),
                    format!("{}/v1", gateway.origin()),
                ),
                ("OPENAI_API_KEY".to_owned(), gateway.key().to_owned()),
                ("OPENAI_MODEL".to_owned(), model.to_owned()),
                ("ANTHROPIC_BASE_URL".to_owned(), gateway.origin()),
                ("ANTHROPIC_API_KEY".to_owned(), gateway.key().to_owned()),
                ("ANTHROPIC_MODEL".to_owned(), model.to_owned()),
            ]);
        }
    }
    Ok(())
}

/// Merges the gateway provider into Codex's provisioned `config.toml` —
/// a TOML merge, so the mounts and settings the provisioner wrote survive
/// untouched.
fn merge_codex_config(
    acp: &mut AcpConfig,
    gateway: &Gateway,
    model: &str,
) -> Result<(), GatewayError> {
    let file = acp
        .files
        .iter_mut()
        .find(|file| {
            file.path
                .file_name()
                .is_some_and(|name| name == "config.toml")
        })
        .ok_or_else(|| {
            config_error("a codex gateway session needs the provisioned config.toml to merge into")
        })?;
    let mut table = file.contents.parse::<toml::Table>().map_err(|error| {
        config_error(format!(
            "the provisioned config.toml does not parse: {error}"
        ))
    })?;
    table.insert(
        "model_provider".to_owned(),
        toml::Value::String("flyco".to_owned()),
    );
    table.insert("model".to_owned(), toml::Value::String(model.to_owned()));
    let mut provider = toml::Table::new();
    provider.insert("name".to_owned(), toml::Value::String("flyco".to_owned()));
    provider.insert(
        "base_url".to_owned(),
        toml::Value::String(format!("{}/v1", gateway.origin())),
    );
    provider.insert(
        "wire_api".to_owned(),
        toml::Value::String("responses".to_owned()),
    );
    provider.insert(
        "env_key".to_owned(),
        toml::Value::String("FLYCO_MODEL_KEY".to_owned()),
    );
    provider.insert(
        "requires_openai_auth".to_owned(),
        toml::Value::Boolean(false),
    );
    let providers = table
        .entry("model_providers".to_owned())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let providers = providers.as_table_mut().ok_or_else(|| {
        config_error("the provisioned config.toml's `model_providers` is not a table")
    })?;
    providers.insert("flyco".to_owned(), toml::Value::Table(provider));
    file.contents = toml::to_string(&table).map_err(|error| {
        config_error(format!(
            "the merged config.toml does not serialize: {error}"
        ))
    })?;
    Ok(())
}

/// The `models.json`/`settings.json` `pi-acp` reads from the isolated
/// agent directory. `apiKey` is the environment *reference* — the literal
/// `$FLYCO_MODEL_KEY`, which the adapter expands at launch — so the file
/// never carries the key itself.
fn pi_files(model: &str, origin: &str) -> Vec<AcpFile> {
    let dir = PathBuf::from(flycod::PI_AGENT_DIR);
    let lookup =
        aither_models::lookup(&format!("xai/{model}")).or_else(|| aither_models::lookup(model));
    let mut registered = serde_json::json!({
        "id": model,
        "name": model,
        "input": ["text", "image"],
        "reasoning": true,
    });
    if let Some(entry) = lookup {
        if let Some(window) = entry.max_input_tokens() {
            registered["contextWindow"] = serde_json::json!(window);
        }
        if let Some(max) = entry.max_output_tokens() {
            registered["maxTokens"] = serde_json::json!(max);
        }
    }
    let models_json = serde_json::json!({
        "providers": {
            "flyco": {
                "baseUrl": format!("{origin}/v1"),
                "api": "openai-responses",
                "apiKey": "$FLYCO_MODEL_KEY",
                "authHeader": true,
                "models": [registered],
            },
        },
    });
    let settings_json = serde_json::json!({
        "defaultProvider": "flyco",
        "defaultModel": model,
        "quietStartup": true,
    });
    vec![
        AcpFile {
            path: dir.join("models.json"),
            contents: models_json.to_string(),
        },
        AcpFile {
            path: dir.join("settings.json"),
            contents: settings_json.to_string(),
        },
    ]
}
