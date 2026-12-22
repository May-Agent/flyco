//! Unified model accounts: subscriptions a session may infer through,
//! independently of which coding harness drives the session.
//!
//! A harness account answers "what may drive this agent?"; a model account
//! answers "what may this session's model traffic be billed to?". Keeping
//! the second question out of [`crate::harness`] is what lets the same
//! `ChatGPT` or Grok subscription serve Claude Code, Codex, Pi, or any other
//! harness attached to a session-local inference gateway.

use serde::{Deserialize, Serialize};

use crate::id::{ModelAccountId, ModelOauthAttemptId};

/// The vendor a unified model account belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, utoipa::ToSchema)]
// `OpenAI` is one product word on the wire (`openai`, never `open_ai`); the
// SQL derive needs the same rule stated in its own attribute language.
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "sql", derive(skyzen::Column))]
#[cfg_attr(feature = "sql", column(rename_all = "lowercase"))]
pub enum ModelProvider {
    /// A `ChatGPT` subscription used through `OpenAI`'s Responses interface.
    OpenAi,
    /// A Grok subscription used through xAI's Responses interface.
    Xai,
}

impl ModelProvider {
    /// The path segment and stored token spelling of this provider.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Xai => "xai",
        }
    }

    /// Parses a path segment into its provider.
    #[must_use]
    pub fn parse(segment: &str) -> Option<Self> {
        match segment {
            "openai" => Some(Self::OpenAi),
            "xai" => Some(Self::Xai),
            _ => None,
        }
    }

    /// The product name a user knows the subscription by.
    #[must_use]
    pub const fn product_name(self) -> &'static str {
        match self {
            Self::OpenAi => "ChatGPT",
            Self::Xai => "Grok",
        }
    }
}

/// Response of `POST /v1/model-accounts/{provider}/oauth/start`.
///
/// The half of the device authorization that redeems the grant — `OpenAI`'s
/// `device_auth_id` or xAI's `device_code` — never reaches the browser. It
/// remains in the control plane's key-value store beside the user who
/// started the attempt, and the opaque attempt id is all the browser holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ModelOauthStart {
    /// Names the device authorization this sign-in is polled against.
    pub attempt_id: ModelOauthAttemptId,
    /// The one-time code the user types at
    /// [`verification_url`](Self::verification_url).
    pub user_code: String,
    /// Where the user approves the code.
    pub verification_url: String,
    /// The approval URL with the code already filled in, where the vendor
    /// provides one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_url_complete: Option<String>,
    /// How long to wait between polls, as the vendor states it and never
    /// below flyco's two-second browser-polling floor.
    pub interval_seconds: u64,
    /// When the device authorization stops being approvable, seconds since
    /// the Unix epoch.
    pub expires_at_unix: u64,
}

/// Body of a model-account OAuth poll that found the sign-in still waiting.
///
/// An approved sign-in answers `201` with the linked [`ModelAccountView`]
/// instead, so the two outcomes are told apart by the status code and never
/// by a nullable field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelOauthPending {
    /// Nobody has approved the code yet. Poll again after
    /// `interval_seconds`; RFC 8628's `slow_down` has already been folded
    /// into it by the control plane.
    Pending {
        /// Seconds to wait before polling again.
        interval_seconds: u64,
    },
}

/// A `ChatGPT` or Grok subscription the user has linked, as
/// `GET /v1/model-accounts` lists it.
///
/// No representation of an account carries its credential; the sealed grant
/// leaves the control plane only when it is provisioned for inference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ModelAccountView {
    /// Identifier.
    pub id: ModelAccountId,
    /// Which vendor this subscription belongs to.
    pub provider: ModelProvider,
    /// Account name as the vendor reports it, or flyco's stable fallback
    /// when the vendor exposes none.
    pub label: String,
    /// When it was linked, seconds since the Unix epoch.
    pub linked_at_unix: u64,
    /// When the current access token expires. The account itself does not
    /// end here: its refresh token is redeemed at the point of use and the
    /// rotated grant is persisted.
    pub expires_at_unix: u64,
}

#[cfg(test)]
mod tests {
    use super::ModelProvider;

    #[test]
    fn provider_wire_tokens_are_single_product_words() {
        assert_eq!(
            serde_json::to_string(&ModelProvider::OpenAi).expect("encode"),
            "\"openai\""
        );
        assert_eq!(
            serde_json::to_string(&ModelProvider::Xai).expect("encode"),
            "\"xai\""
        );
        assert_eq!(
            serde_json::from_str::<ModelProvider>(r#""openai""#).expect("decode"),
            ModelProvider::OpenAi
        );
        assert!(serde_json::from_str::<ModelProvider>(r#""open_ai""#).is_err());
    }
}
