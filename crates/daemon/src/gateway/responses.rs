//! The `OpenAI` Responses routes: `POST /v1/responses` and
//! `POST /v1/responses/compact`. Items are opaque — the gateway
//! validates the envelope and moves raw bytes, never reserializing a
//! reasoning or compaction payload.

use futures_util::StreamExt as _;
use hyper::body::Bytes;
use hyper::{Response, StatusCode};
use serde_json::value::RawValue;

use super::{
    Body, Core, Failure, ModelProvider, assemble, bad, field_str, json, raw_member, stream,
    top_level,
};

/// `ChatGPT`'s backend drops requests carrying these; Grok accepts them.
const CHATGPT_OMITTED: &[&str] = &[
    "max_output_tokens",
    "temperature",
    "top_p",
    "metadata",
    "prompt_cache_retention",
    "truncation",
    "user",
    "background",
];

/// `/v1/responses` — streaming or buffered, per the request's `stream`.
pub async fn create(core: &Core, body: Bytes) -> Result<Response<Body>, Failure> {
    let mut fields = top_level(&body)?;
    let model = field_str(&fields, "model")?;
    match model.as_deref() {
        Some(model) if model == core.model.model.as_str() => {}
        Some(model) => {
            return Err(Failure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("unknown model `{model}`"),
            ));
        }
        None => return Err(bad("`model` is required")),
    }
    if fields.contains_key("previous_response_id") || fields.contains_key("conversation") {
        return Err(Failure::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "this gateway serves only stateless requests".to_owned(),
        ));
    }

    // `input` must be a string or an array of objects — one structural
    // check, no second parse of the opaque items.
    let Some(input) = fields.remove("input") else {
        return Err(bad("`input` is required"));
    };
    checked_input(&input)?;

    let want_stream = fields
        .get("stream")
        .map(|raw| serde_json::from_str::<bool>(raw.get()))
        .transpose()
        .map_err(|_| bad("`stream` must be a boolean"))?
        .unwrap_or(false);

    let mut include = fields
        .remove("include")
        .map(|raw| serde_json::from_str::<Vec<String>>(raw.get()))
        .transpose()
        .map_err(|_| bad("`include` must be an array of strings"))?
        .unwrap_or_default();
    let encrypted = "reasoning.encrypted_content".to_owned();
    if !include.contains(&encrypted) {
        include.push(encrypted);
    }

    // The session's chosen effort rides every request centrally — the
    // harness's own level knob was cleared at launch.
    if let Some(effort) = core.model.effort.as_deref() {
        super::set_reasoning_effort(&mut fields, effort)?;
    }

    // The request is rebuilt top-level — item bytes stay `RawValue`s.
    if core.provider == ModelProvider::OpenAi {
        for name in CHATGPT_OMITTED {
            fields.remove(*name);
        }
        if !fields.contains_key("instructions") {
            // The Codex backend requires the field; an absent
            // instruction is an empty one, never an invented prompt.
            fields.insert(
                "instructions".to_owned(),
                raw_member(&serde_json::json!("")),
            );
        }
    }
    fields.remove("stream");
    fields.insert("store".to_owned(), raw_member(&serde_json::json!(false)));
    fields.insert("stream".to_owned(), raw_member(&serde_json::json!(true)));
    fields.insert("include".to_owned(), raw_member(&include));

    // String input becomes a one-message array; a `system` message's
    // role becomes `developer` for `ChatGPT` — other items stay raw.
    if core.provider == ModelProvider::OpenAi {
        let input = if input.get().trim_start().starts_with('"') {
            let text: String =
                serde_json::from_str(input.get()).map_err(|_| bad("`input` is not a string"))?;
            raw_member(&serde_json::json!([{
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }],
            }]))
        } else {
            normalize_system(&input)
        };
        fields.insert("input".to_owned(), input);
    } else {
        fields.insert("input".to_owned(), input);
    }

    let upstream_body = Bytes::from(assemble(&fields));
    let upstream = stream::post(core, "/responses", upstream_body, true).await?;
    if !upstream.status().is_success() {
        return Err(stream::status_failure(&upstream));
    }
    if want_stream {
        return Ok(super::sse(stream::relay_sse(upstream.into_body())));
    }
    complete(upstream.into_body()).await
}

/// The buffered `POST /v1/responses` answer: the terminal event's
/// `response` member, raw bytes — whitespace, escapes, and unknown
/// members survive untouched.
async fn complete(body: zenwave::Body) -> Result<Response<Body>, Failure> {
    #[derive(serde::Deserialize)]
    struct Completed<'a> {
        #[serde(borrow)]
        response: &'a RawValue,
    }
    let mut events = Box::pin(stream::sse_events(body));
    while let Some(event) = events.next().await {
        let event = event.map_err(stream::UpstreamFailure::into_failure)?;
        match event.kind() {
            "response.completed" | "response.incomplete" => {
                let terminal = serde_json::from_str::<Completed>(&event.data)
                    .map_err(|_| stream::UpstreamFailure::Malformed.into_failure())?;
                let raw = terminal.response.get();
                if !raw.starts_with('{') || raw.len() > super::MAX_BODY_BYTES {
                    return Err(stream::UpstreamFailure::Malformed.into_failure());
                }
                return Ok(json(raw.as_bytes().to_vec()));
            }
            "error" | "response.failed" => break,
            _ => {}
        }
    }
    Err(stream::UpstreamFailure::Malformed.into_failure())
}

/// `input` must be an array of items or a bare string. The check reads
/// the first byte and validates shape once — `[` means every element
/// starts `{`, `"` means the string parses; opaque bytes stay borrowed.
fn checked_input(input: &RawValue) -> Result<(), Failure> {
    match input.get().trim_start().as_bytes().first() {
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(input.get())
                .map_err(|_| bad("`input` must be a string or an array of items"))?;
            let objects = items
                .iter()
                .all(|item| item.get().trim_start().starts_with('{'));
            if objects {
                Ok(())
            } else {
                Err(bad("`input` must be a string or an array of items"))
            }
        }
        Some(b'"') => serde_json::from_str::<String>(input.get())
            .map(|_| ())
            .map_err(|_| bad("`input` must be a string or an array of items")),
        _ => Err(bad("`input` must be a string or an array of items")),
    }
}

/// Re-emit an `input` array with `system` messages renamed `developer`.
/// Items that are not system messages come through byte-identical.
#[derive(serde::Deserialize)]
struct Roles<'a> {
    #[serde(borrow)]
    role: Option<&'a str>,
}

fn normalize_system(input: &RawValue) -> Box<RawValue> {
    let items: Vec<&RawValue> = serde_json::from_str(input.get()).unwrap_or_default();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let system = serde_json::from_str::<Roles>(item.get())
            .is_ok_and(|roles| roles.role == Some("system"));
        if system
            && let Ok(mut map) =
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(item.get())
        {
            map.insert(
                "role".to_owned(),
                serde_json::Value::String("developer".to_owned()),
            );
            out.push(raw_member(&serde_json::Value::Object(map)));
        } else {
            out.push(item.to_owned());
        }
    }
    raw_member(&out)
}

/// `/v1/responses/compact` — move the client's JSON to
/// `/responses/compact` upstream and the answer back, bytes unchanged
/// past the envelope checks.
pub async fn compact(core: &Core, body: Bytes) -> Result<Response<Body>, Failure> {
    let fields = top_level(&body)?;
    let model = field_str(&fields, "model")?;
    match model.as_deref() {
        Some(model) if model == core.model.model.as_str() => {}
        Some(model) => {
            return Err(Failure::new(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("unknown model `{model}`"),
            ));
        }
        None => return Err(bad("`model` is required")),
    }
    if fields
        .get("input")
        .is_none_or(|raw| checked_input(raw).is_err())
    {
        return Err(bad("`input` must be a string or an array of items"));
    }
    let upstream = stream::post(core, "/responses/compact", body, false).await?;
    if !upstream.status().is_success() {
        return Err(stream::status_failure(&upstream));
    }
    let bytes = stream::bounded(upstream.into_body())
        .await
        .map_err(stream::UpstreamFailure::into_failure)?;
    Ok(json(bytes))
}
