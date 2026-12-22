//! The `Anthropic` Messages routes: `POST /v1/messages` and
//! `POST /v1/messages/count_tokens`.
//!
//! The request is Anthropic's; the upstream is Responses. Every
//! conversation is canonicalized through [`aither_core::llm`] first — an
//! `LLMRequest` of `Message`s, `ToolDefinition`s and `Parameters` — then
//! encoded onto the Responses wire. `aither-core` is what the canonical
//! form is, not a mock: the tokenizer's `count_request` and the
//! `ReasoningState` round-trip both live there.
//!
//! Thinking replay is the subtle half. `aither-core` binds reasoning
//! state to its provider; Anthropic binds it to a `signature` on a
//! `thinking` block. The bridge is [`sign`]/[`open`]: the raw upstream
//! item is enveloped with provider, model and kind, and a signature
//! naming another provider, another model, or a kind that is not
//! `reasoning`/`compaction` is rejected rather than replayed.

use std::str::FromStr;

use aither_core::llm::model::Parameters;
use aither_core::llm::tool::ToolDefinition;
use aither_core::llm::{Attachment, LLMRequest, Message, ReasoningState, ToolCall};
use base64::Engine as _;
use flyco_core::ModelProvider;
use futures_util::StreamExt as _;
use hyper::StatusCode;
use hyper::body::Bytes;
use hyper::{Response, header};
use mime::Mime;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use super::stream::{self, SseEvent};
use super::{Body, Core, Failure, bad, json, raw_member};

fn upstream(error: stream::UpstreamFailure) -> Failure {
    error.into_failure()
}

// ---------------------------------------------------------------------------
// Request shapes
// ---------------------------------------------------------------------------

/// `POST /v1/messages`, as much as the gateway reads. Unknown top-level
/// fields are tolerated — Anthropic clients grow them often — but the
/// blocks below are strict: an input shape the gateway cannot express is
/// a `400`, never a silently dropped block.
#[derive(Debug, Deserialize)]
struct MessagesRequest {
    model: String,
    /// `None` is only legal for `count_tokens`; `create` requires it.
    max_tokens: Option<u32>,
    #[serde(default)]
    messages: Vec<InMessage>,
    #[serde(default)]
    system: Option<SystemInput>,
    #[serde(default)]
    tools: Vec<InTool>,
    #[serde(default)]
    tool_choice: Option<InToolChoice>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    top_p: Option<f32>,
    #[serde(default)]
    thinking: Option<InThinking>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SystemInput {
    Text(String),
    Blocks(Vec<SystemBlock>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum SystemBlock {
    Text {
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct InMessage {
    role: InRole,
    content: MessageContent,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum InRole {
    User,
    Assistant,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Blocks(Vec<Block>),
}

/// A content block inside a message — the typed set the gateway can
/// express. Anything else is a `400`, not a dropped block.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Block {
    Text {
        text: String,
    },
    Image {
        source: ImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    ToolResult {
        tool_use_id: String,
        #[serde(default)]
        content: Option<ToolResultContent>,
        #[serde(default)]
        is_error: bool,
    },
    /// The visible summary is on the raw item already; only the
    /// `signature` replays. `_thinking` keeps the parse strict.
    Thinking {
        #[serde(rename = "thinking")]
        _thinking: String,
        signature: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ImageSource {
    Base64 { media_type: String, data: String },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ToolResultContent {
    Text(String),
    Blocks(Vec<ToolResultBlock>),
}

/// The content a `tool_result` carries — text and base64 images only.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolResultBlock {
    Text { text: String },
    Image { source: ImageSource },
}

#[derive(Debug, Deserialize)]
struct InTool {
    name: String,
    #[serde(default)]
    description: Option<String>,
    input_schema: Value,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InToolChoice {
    Auto {
        #[serde(default)]
        disable_parallel_tool_use: bool,
    },
    Any {
        #[serde(default)]
        disable_parallel_tool_use: bool,
    },
    None,
    Tool {
        name: String,
        #[serde(default)]
        disable_parallel_tool_use: bool,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InThinking {
    Enabled,
    /// `adaptive` asks for the same provider reasoning as `enabled`.
    Adaptive,
    Disabled,
}

// ---------------------------------------------------------------------------
// Signatures: Anthropic `thinking.signature` <-> aither ReasoningState
// ---------------------------------------------------------------------------

/// The envelope's tag — a signature minted for anything else is foreign.
const SIGNATURE_TAG: &str = "flyco.reasoning.v1";

/// The signature envelope: provider/model/kind binding plus the raw
/// item's JSON. One typed shape both `sign_for` writes and `open` reads.
#[derive(serde::Serialize, serde::Deserialize)]
struct Envelope {
    tag: String,
    provider: String,
    model: String,
    kind: String,
    /// The raw upstream item's JSON, verbatim.
    payload: String,
}

/// The `type` member of a raw item — the payload's own word for what it
/// is, checked against the envelope's.
#[derive(serde::Deserialize)]
struct ItemKind {
    #[serde(rename = "type")]
    kind: String,
}

/// The `signature` an emitted `thinking` block carries: base64 of the
/// envelope binding provider, model, kind, and the raw item to replay.
fn sign_for(provider: ModelProvider, model: &str, kind: &'static str, raw: String) -> String {
    let envelope = Envelope {
        tag: SIGNATURE_TAG.to_owned(),
        provider: provider.as_str().to_owned(),
        model: model.to_owned(),
        kind: kind.to_owned(),
        payload: raw,
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&envelope).expect("a signature envelope serializes"))
}

/// The [`ReasoningState`] a signature opens to — or a `400` when the
/// signature is not this gateway's own for this provider and model.
fn open(core: &Core, signature: &str) -> Result<ReasoningState, Failure> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| bad("a thinking block's `signature` is not readable"))?;
    let envelope: Envelope = serde_json::from_slice(&bytes)
        .map_err(|_| bad("a thinking block's `signature` is not readable"))?;
    if envelope.tag != SIGNATURE_TAG
        || envelope.provider != core.provider.as_str()
        || envelope.model != core.model.model
        || !matches!(envelope.kind.as_str(), "reasoning" | "compaction")
    {
        return Err(bad(
            "a thinking block's `signature` does not belong to this model",
        ));
    }
    // The payload's own `type` must match the envelope's claim: a valid
    // signature that wraps a foreign item is still foreign.
    let kind: ItemKind = serde_json::from_str(&envelope.payload)
        .map_err(|_| bad("a thinking block's `signature` wraps no response item"))?;
    if kind.kind != envelope.kind {
        return Err(bad(
            "a thinking block's `signature` wraps a different item kind",
        ));
    }
    Ok(ReasoningState::new(
        core.provider.as_str(),
        envelope.payload,
    ))
}

// ---------------------------------------------------------------------------
// Incoming -> canonical -> Responses input
// ---------------------------------------------------------------------------

/// The raster types Anthropic documents; anything else is a `400`.
const IMAGE_TYPES: &[&str] = &["image/png", "image/jpeg", "image/gif", "image/webp"];

/// One `image` block's data URL and MIME type, as an [`Attachment`].
fn attachment(source: &ImageSource) -> Result<Attachment, Failure> {
    let ImageSource::Base64 { media_type, data } = source;
    if !IMAGE_TYPES.contains(&media_type.as_str()) {
        return Err(bad(format!(
            "an image's `media_type` `{media_type}` is unsupported"
        )));
    }
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| bad("an image's `data` is not valid base64"))?;
    let mime = Mime::from_str(media_type)
        .map_err(|_| bad("an image's `media_type` is not a MIME type"))?;
    let url = Url::parse(&format!("data:{media_type};base64,{data}"))
        .map_err(|_| bad("an image's `data` is not a data URL"))?;
    Ok(Attachment::new(url, mime))
}

/// A `tool_result`'s content as (text, attachments).
fn tool_result_parts(
    content: Option<&ToolResultContent>,
) -> Result<(String, Vec<Attachment>), Failure> {
    let mut text = String::new();
    let mut attachments = Vec::new();
    match content {
        None => {}
        Some(ToolResultContent::Text(inner)) => text.push_str(inner),
        Some(ToolResultContent::Blocks(blocks)) => {
            for block in blocks {
                match block {
                    ToolResultBlock::Text { text: part } => text.push_str(part),
                    ToolResultBlock::Image { source } => {
                        attachments.push(attachment(source)?);
                    }
                }
            }
        }
    }
    Ok((text, attachments))
}

/// One `user` message's blocks — tool results become their own items,
/// text and images group into the user message.
fn user_blocks(blocks: &[Block]) -> Result<Vec<Message>, Failure> {
    let mut messages = Vec::new();
    let mut text = String::new();
    let mut attachments = Vec::new();
    let flush =
        |messages: &mut Vec<Message>, text: &mut String, attachments: &mut Vec<Attachment>| {
            if !text.is_empty() || !attachments.is_empty() {
                messages.push(Message::User {
                    content: std::mem::take(text),
                    attachments: std::mem::take(attachments),
                });
            }
        };
    for block in blocks {
        match block {
            Block::Text { text: part } => {
                // Text after an image starts a fresh message so the
                // original interleave survives the flat content shape.
                if !attachments.is_empty() {
                    flush(&mut messages, &mut text, &mut attachments);
                }
                text.push_str(part);
            }
            Block::Image { source } => attachments.push(attachment(source)?),
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                if tool_use_id.is_empty() {
                    return Err(bad("a `tool_result` block has an empty `tool_use_id`"));
                }
                flush(&mut messages, &mut text, &mut attachments);
                let (mut content, images) = tool_result_parts(content.as_ref())?;
                if *is_error && !content.is_empty() {
                    content = format!("Error: {content}");
                }
                messages.push(Message::tool(tool_use_id.clone(), content).with_attachments(images));
            }
            Block::ToolUse { .. } | Block::Thinking { .. } => {
                return Err(bad(
                    "a `user` message cannot carry tool_use or thinking blocks",
                ));
            }
        }
    }
    flush(&mut messages, &mut text, &mut attachments);
    Ok(messages)
}

/// One `assistant` message's blocks as canonical messages — one
/// message per contiguous run of the same block kind, so a
/// `thinking`/`text`/`tool_use`/`text` sequence replays in the order it was
/// written instead of collapsing reasoning ahead of everything else.
fn assistant_blocks(core: &Core, blocks: &[Block]) -> Result<Vec<Message>, Failure> {
    enum Run {
        Text(String),
        Reasoning(Vec<ReasoningState>),
        Calls(Vec<ToolCall>),
    }

    let flush = |run: &mut Option<Run>, messages: &mut Vec<Message>| match run.take() {
        Some(Run::Text(text)) => messages.push(Message::assistant(text)),
        Some(Run::Reasoning(states)) => {
            messages.push(Message::assistant_with_reasoning("", Vec::new(), states));
        }
        Some(Run::Calls(calls)) => {
            messages.push(Message::assistant_with_reasoning("", calls, Vec::new()));
        }
        None => {}
    };

    let mut messages = Vec::new();
    let mut run: Option<Run> = None;
    for block in blocks {
        match block {
            Block::Text { text: part } => {
                if let Some(Run::Text(text)) = &mut run {
                    text.push_str(part);
                } else {
                    flush(&mut run, &mut messages);
                    run = Some(Run::Text(part.clone()));
                }
            }
            Block::Thinking { signature, .. } => {
                let state = open(core, signature)?;
                if let Some(Run::Reasoning(states)) = &mut run {
                    states.push(state);
                } else {
                    flush(&mut run, &mut messages);
                    run = Some(Run::Reasoning(vec![state]));
                }
            }
            Block::ToolUse { id, name, input } => {
                if id.is_empty() {
                    return Err(bad("a `tool_use` block has an empty `id`"));
                }
                if !input.is_object() {
                    return Err(bad("a `tool_use` block's `input` must be an object"));
                }
                let call = ToolCall::new(id.clone(), name.clone(), input.clone());
                if let Some(Run::Calls(calls)) = &mut run {
                    calls.push(call);
                } else {
                    flush(&mut run, &mut messages);
                    run = Some(Run::Calls(vec![call]));
                }
            }
            Block::Image { .. } | Block::ToolResult { .. } => {
                return Err(bad(
                    "an `assistant` message cannot carry image or tool_result blocks",
                ));
            }
        }
    }
    flush(&mut run, &mut messages);
    Ok(messages)
}

/// Anthropic input to the canonical conversation — one `Vec<Message>` in
/// order, `ReasoningState`s validated, tool result ids preserved.
fn to_canonical(
    core: &Core,
    request: &MessagesRequest,
) -> Result<(Vec<Message>, String, Vec<ToolDefinition>), Failure> {
    let instructions = match &request.system {
        None => String::new(),
        Some(SystemInput::Text(text)) => text.clone(),
        Some(SystemInput::Blocks(blocks)) => {
            let mut text = String::new();
            for block in blocks {
                match block {
                    SystemBlock::Text { text: part } => text.push_str(part),
                    SystemBlock::Other => {
                        return Err(bad("a `system` block must be text"));
                    }
                }
            }
            text
        }
    };

    let mut messages = Vec::new();
    if !instructions.is_empty() {
        // The canonical request carries the system text so counting sees
        // it; the wire encoder drops it in favour of `instructions`.
        messages.push(Message::system(instructions.clone()));
    }
    for input in &request.messages {
        match &input.content {
            MessageContent::Text(text) => {
                let message = match input.role {
                    InRole::User => Message::user(text.clone()),
                    InRole::Assistant => Message::assistant(text.clone()),
                };
                messages.push(message);
            }
            MessageContent::Blocks(blocks) => match input.role {
                InRole::User => messages.extend(user_blocks(blocks)?),
                InRole::Assistant => messages.extend(assistant_blocks(core, blocks)?),
            },
        }
    }

    let mut tools = Vec::new();
    for tool in &request.tools {
        let definition = ToolDefinition::from_parts(
            tool.name.clone().into(),
            tool.description.clone().unwrap_or_default().into(),
            tool.input_schema.clone(),
        )
        .map_err(|_| {
            bad(format!(
                "tool `{}`'s `input_schema` is not a schema",
                tool.name
            ))
        })?;
        tools.push(definition);
    }

    Ok((messages, instructions, tools))
}

/// The canonical `LLMRequest` the token counter and the encoder share.
fn to_llm_request(core: &Core, request: &MessagesRequest) -> Result<(LLMRequest, String), Failure> {
    let (messages, instructions, tools) = to_canonical(core, request)?;
    let parameters = Parameters {
        max_tokens: request.max_tokens,
        temperature: request.temperature,
        top_p: request.top_p,
        ..Parameters::default()
    };
    let llm = LLMRequest::new(messages)
        .with_parameters(parameters)
        .with_tool_definitions(tools);
    Ok((llm, instructions))
}

/// Canonical messages as Responses `input` items — the encoding
/// `aither-openai` uses, with reasoning payloads replayed as raw items
/// and tool results carrying images as `input_image` parts.
fn to_input_items(
    core: &Core,
    llm: &LLMRequest,
) -> Result<Vec<Box<serde_json::value::RawValue>>, Failure> {
    let mut items: Vec<Box<serde_json::value::RawValue>> = Vec::new();
    for message in llm.messages() {
        match message {
            Message::User {
                content,
                attachments,
            } => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(serde_json::json!({"type": "input_text", "text": content}));
                }
                for attachment in attachments {
                    parts.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": attachment.url().as_str(),
                    }));
                }
                items.push(raw_member(&serde_json::json!({
                    "type": "message",
                    "role": "user",
                    "content": parts,
                })));
            }
            Message::Assistant {
                content,
                tool_calls,
                reasoning,
            } => {
                for state in reasoning {
                    let payload = state
                        .payload_for(core.provider.as_str())
                        .ok_or_else(|| bad("a thinking signature belongs to another provider"))?;
                    // The signed item replays verbatim — whitespace,
                    // escapes, and unknown members intact.
                    items.push(
                        serde_json::value::RawValue::from_string(payload.to_owned()).map_err(
                            |_| bad("a thinking signature's payload is not a response item"),
                        )?,
                    );
                }
                if !content.is_empty() || (tool_calls.is_empty() && reasoning.is_empty()) {
                    items.push(raw_member(&serde_json::json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": content }],
                    })));
                }
                for call in tool_calls {
                    if call.id.is_empty() {
                        return Err(bad("a tool_use block has an empty `id`"));
                    }
                    items.push(raw_member(&serde_json::json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments_json(),
                    })));
                }
            }
            Message::Tool {
                content,
                tool_call_id,
                attachments,
            } => {
                if tool_call_id.is_empty() {
                    return Err(bad("a tool_result has an empty `tool_use_id`"));
                }
                let output = if attachments.is_empty() {
                    serde_json::json!(content)
                } else {
                    let mut parts =
                        vec![serde_json::json!({"type": "input_text", "text": content})];
                    for attachment in attachments {
                        parts.push(serde_json::json!({
                            "type": "input_image",
                            "image_url": attachment.url().as_str(),
                        }));
                    }
                    serde_json::json!(parts)
                };
                items.push(raw_member(&serde_json::json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": output,
                })));
            }
            Message::System { .. } | Message::Configuration { .. } => {
                // `system` is the request's `instructions`, not an input
                // item — see `to_wire`.
            }
        }
    }
    Ok(items)
}

/// The Anthropic request as the Responses request body upstream gets:
/// a top-level member map whose `input` items keep their raw bytes.
fn to_wire(
    core: &Core,
    request: &MessagesRequest,
    llm: &LLMRequest,
    instructions: &str,
) -> Result<Vec<u8>, Failure> {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert(
        "model".to_owned(),
        raw_member(&serde_json::json!(core.model.model)),
    );
    fields.insert("input".to_owned(), raw_member(&to_input_items(core, llm)?));
    fields.insert("store".to_owned(), raw_member(&serde_json::json!(false)));
    fields.insert("stream".to_owned(), raw_member(&serde_json::json!(true)));
    fields.insert(
        "include".to_owned(),
        raw_member(&serde_json::json!(["reasoning.encrypted_content"])),
    );
    if !instructions.is_empty() || core.provider == ModelProvider::OpenAi {
        // The Codex backend requires the field; an absent `system` is
        // an empty instruction, never an invented prompt.
        fields.insert(
            "instructions".to_owned(),
            raw_member(&serde_json::json!(instructions)),
        );
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = llm
            .tool_definitions()
            .iter()
            .map(|definition| {
                serde_json::json!({
                    "type": "function",
                    "name": definition.name(),
                    "description": definition.description(),
                    "parameters": definition.arguments_openai_schema_ref(),
                })
            })
            .collect();
        fields.insert("tools".to_owned(), raw_member(&tools));
    }
    if let Some(choice) = &request.tool_choice {
        let (chosen, parallel) = match choice {
            InToolChoice::Auto {
                disable_parallel_tool_use,
            } => (serde_json::json!("auto"), *disable_parallel_tool_use),
            InToolChoice::Any {
                disable_parallel_tool_use,
            } => (serde_json::json!("required"), *disable_parallel_tool_use),
            InToolChoice::None => (serde_json::json!("none"), false),
            InToolChoice::Tool {
                name,
                disable_parallel_tool_use,
            } => (
                serde_json::json!({"type": "function", "name": name}),
                *disable_parallel_tool_use,
            ),
        };
        fields.insert("tool_choice".to_owned(), raw_member(&chosen));
        if parallel {
            fields.insert(
                "parallel_tool_calls".to_owned(),
                raw_member(&serde_json::json!(false)),
            );
        }
    }
    if matches!(
        &request.thinking,
        Some(InThinking::Enabled | InThinking::Adaptive)
    ) {
        fields.insert(
            "reasoning".to_owned(),
            raw_member(&serde_json::json!({ "summary": "auto" })),
        );
    }
    // The session's chosen effort rides every request centrally — the
    // harness's own level knob was cleared at launch.
    if let Some(effort) = core.model.effort.as_deref() {
        super::set_reasoning_effort(&mut fields, effort)?;
    }
    if core.provider == ModelProvider::Xai {
        if let Some(max_tokens) = request.max_tokens {
            fields.insert(
                "max_output_tokens".to_owned(),
                raw_member(&serde_json::json!(max_tokens)),
            );
        }
        if let Some(temperature) = request.temperature {
            fields.insert(
                "temperature".to_owned(),
                raw_member(&serde_json::json!(temperature)),
            );
        }
        if let Some(top_p) = request.top_p {
            fields.insert("top_p".to_owned(), raw_member(&serde_json::json!(top_p)));
        }
    }
    Ok(super::assemble(&fields))
}

// ---------------------------------------------------------------------------
// Upstream SSE -> Anthropic events: one state machine, two consumers
// ---------------------------------------------------------------------------

/// One emitted SSE block, `event:` name and `data:` JSON.
#[derive(Debug)]
struct Out {
    name: &'static str,
    data: Value,
}

impl Out {
    fn to_bytes(&self) -> Bytes {
        Bytes::from(format!("event: {}\ndata: {}\n\n", self.name, self.data))
    }
}

/// An output item's own `item` member, borrowed raw — byte identity for
/// whatever the gateway does not need to read.
#[derive(serde::Deserialize)]
struct WithItem<'a> {
    #[serde(borrow)]
    item: &'a serde_json::value::RawValue,
    #[serde(default)]
    output_index: Option<u64>,
}

/// The members of an item the translator reads; the item's bytes stay
/// raw regardless.
#[derive(serde::Deserialize)]
struct ItemShape<'a> {
    #[serde(rename = "type", borrow)]
    kind: &'a str,
    #[serde(borrow)]
    call_id: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    name: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    arguments: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    content: Option<Vec<Part<'a>>>,
}

/// A message item's content part — for the no-deltas text fallback.
#[derive(serde::Deserialize)]
struct Part<'a> {
    #[serde(rename = "type", borrow)]
    kind: &'a str,
    #[serde(borrow)]
    text: Option<std::borrow::Cow<'a, str>>,
}

/// A terminal event's `response` member — output items borrowed raw so
/// a completion synthesized from them keeps byte identity.
#[derive(serde::Deserialize)]
struct Terminal<'a> {
    #[serde(borrow)]
    response: TerminalResponse<'a>,
}

#[derive(serde::Deserialize)]
struct TerminalResponse<'a> {
    #[serde(default, borrow)]
    output: Vec<&'a serde_json::value::RawValue>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    incomplete_details: Option<Value>,
}

/// One content block under construction.
#[derive(Debug)]
struct ContentBlock {
    kind: BlockKind,
    /// Accumulated `text`/`thinking`.
    text: String,
    signature: Option<String>,
    call_id: String,
    name: String,
    arguments: String,
    closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    ToolUse,
}

/// A `function_call` waiting on its `done` — fragments buffer by
/// `output_index`; the whole `tool_use` block emits contiguously so
/// parallel calls never interleave.
#[derive(Debug, Default)]
struct PendingCall {
    call_id: String,
    name: String,
    arguments: String,
    done: bool,
}

/// Responses SSE to Anthropic SSE — the one machine both the streamed
/// answer and the buffered aggregation run through.
struct Translator {
    provider: ModelProvider,
    model: String,
    /// `msg_` id the client sees.
    id: String,
    started: bool,
    failed: bool,
    saw_terminal: bool,
    stop_reason: &'static str,
    usage: Value,
    /// Emitted content blocks, in order — their position is the
    /// Anthropic `index`.
    blocks: Vec<ContentBlock>,
    /// `output_index` of a not-yet-closed text/thinking block.
    by_output: std::collections::HashMap<usize, usize>,
    /// `function_call`s buffered until their whole block can emit.
    pending_tools: std::collections::BTreeMap<usize, PendingCall>,
    /// `output_index`es whose `done` has already been processed — the
    /// terminal response's output never duplicates one.
    done_items: std::collections::BTreeSet<usize>,
}

impl Translator {
    fn new(core: &Core) -> Self {
        Self {
            provider: core.provider,
            model: core.model.model.clone(),
            id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
            started: false,
            failed: false,
            saw_terminal: false,
            stop_reason: "end_turn",
            usage: serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
            blocks: Vec::new(),
            by_output: std::collections::HashMap::new(),
            pending_tools: std::collections::BTreeMap::new(),
            done_items: std::collections::BTreeSet::new(),
        }
    }

    /// The `message_start` every stream opens with.
    fn message_start(&mut self) -> Out {
        self.started = true;
        Out {
            name: "message_start",
            data: serde_json::json!({
                "type": "message_start",
                "message": {
                    "id": self.id,
                    "type": "message",
                    "role": "assistant",
                    "model": self.model,
                    "content": [],
                    "stop_reason": null,
                    "stop_sequence": null,
                    "usage": {"input_tokens": 0, "output_tokens": 0},
                },
            }),
        }
    }

    /// Open a text/thinking block at `output_index`.
    fn open_block(&mut self, output_index: usize, kind: BlockKind, start: &Value) -> Vec<Out> {
        let index = self.blocks.len();
        self.blocks.push(ContentBlock {
            kind,
            text: String::new(),
            signature: None,
            call_id: String::new(),
            name: String::new(),
            arguments: String::new(),
            closed: false,
        });
        self.by_output.insert(output_index, index);
        vec![Out {
            name: "content_block_start",
            data: serde_json::json!({
                "type": "content_block_start",
                "index": index,
                "content_block": start,
            }),
        }]
    }

    /// Close an open block.
    fn close_block(&mut self, slot: usize) -> Vec<Out> {
        let block = &mut self.blocks[slot];
        if block.closed {
            return Vec::new();
        }
        block.closed = true;
        self.by_output.retain(|_, occupied| *occupied != slot);
        vec![Out {
            name: "content_block_stop",
            data: serde_json::json!({"type": "content_block_stop", "index": slot}),
        }]
    }

    /// One `content_block_delta` for `slot`.
    fn delta(slot: usize, delta: &Value) -> Out {
        Out {
            name: "content_block_delta",
            data: serde_json::json!({
                "type": "content_block_delta",
                "index": slot,
                "delta": delta,
            }),
        }
    }

    /// Emit one complete `tool_use` block contiguously — start, the
    /// whole arguments as one `input_json_delta`, stop. `Err` when the
    /// arguments are not a JSON object: a tool call without them is a
    /// malformed stream, not an empty call.
    fn emit_tool(&mut self, call: &PendingCall, out: &mut Vec<Out>) -> Result<(), ()> {
        let Ok(parsed) = serde_json::from_str::<Value>(&call.arguments) else {
            return Err(());
        };
        if !parsed.is_object() || call.call_id.is_empty() || call.name.is_empty() {
            return Err(());
        }
        let index = self.blocks.len();
        self.blocks.push(ContentBlock {
            kind: BlockKind::ToolUse,
            text: String::new(),
            signature: None,
            call_id: call.call_id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            closed: true,
        });
        out.push(Out {
            name: "content_block_start",
            data: serde_json::json!({
                "type": "content_block_start",
                "index": index,
                "content_block": {
                    "type": "tool_use",
                    "id": call.call_id,
                    "name": call.name,
                    "input": {},
                },
            }),
        });
        out.push(Self::delta(
            index,
            &serde_json::json!({
                "type": "input_json_delta",
                "partial_json": call.arguments,
            }),
        ));
        out.push(Out {
            name: "content_block_stop",
            data: serde_json::json!({"type": "content_block_stop", "index": index}),
        });
        Ok(())
    }

    /// Emit pending tools whose `output_index` leads the queue and is
    /// `done` — strictly ascending order.
    fn drain_tools(&mut self, out: &mut Vec<Out>) -> Result<(), ()> {
        while self
            .pending_tools
            .first_key_value()
            .is_some_and(|(_, call)| call.done)
        {
            let (_, call) = self.pending_tools.pop_first().expect("front");
            self.emit_tool(&call, out)?;
        }
        Ok(())
    }

    /// One upstream event to zero or more Anthropic events. Malformed
    /// JSON is a failure — a relay that cannot read an event cannot
    /// vouch for the stream.
    fn translate(&mut self, event: &SseEvent) -> Vec<Out> {
        let mut out = Vec::new();
        if !self.started {
            out.push(self.message_start());
        }
        if self.failed || self.saw_terminal {
            return out;
        }
        if event.data.trim() == "[DONE]" {
            return out;
        }
        if serde_json::from_str::<&serde_json::value::RawValue>(&event.data).is_err() {
            out.extend(self.on_upstream_failed());
            return out;
        }
        match event.kind() {
            "response.output_item.added" => {
                let Ok(with) = serde_json::from_str::<WithItem>(&event.data) else {
                    out.extend(self.on_upstream_failed());
                    return out;
                };
                out.extend(self.on_item_added(&with));
            }
            "response.output_text.delta" => self.on_text_delta(&event.data, &mut out),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.on_thinking_delta(&event.data, &mut out);
            }
            "response.function_call_arguments.delta" => {
                self.on_arguments_delta(&event.data);
            }
            "response.output_item.done" => {
                let Ok(with) = serde_json::from_str::<WithItem>(&event.data) else {
                    out.extend(self.on_upstream_failed());
                    return out;
                };
                self.complete_item(with.output_index.unwrap_or(u64::MAX), with.item, &mut out);
            }
            "response.completed" | "response.incomplete" => {
                let Ok(terminal) = serde_json::from_str::<Terminal>(&event.data) else {
                    out.extend(self.on_upstream_failed());
                    return out;
                };
                out.extend(self.on_terminal(event.kind(), &terminal));
            }
            "response.failed" | "error" => out.extend(self.on_upstream_failed()),
            _ => {}
        }
        out
    }

    /// The `output_index` an event's `data` addresses.
    fn output_index(data: &str) -> usize {
        #[derive(serde::Deserialize)]
        struct Indexed {
            #[serde(default)]
            output_index: Option<u64>,
        }
        serde_json::from_str::<Indexed>(data)
            .ok()
            .and_then(|parsed| parsed.output_index)
            .and_then(|index| usize::try_from(index).ok())
            .unwrap_or(usize::MAX)
    }

    /// An output item opened: text/thinking blocks start immediately,
    /// `function_call`s wait for `done` so they emit contiguously.
    fn on_item_added(&mut self, with: &WithItem) -> Vec<Out> {
        let Ok(shape) = serde_json::from_str::<ItemShape>(with.item.get()) else {
            return Vec::new();
        };
        let output_index = with
            .output_index
            .and_then(|index| usize::try_from(index).ok())
            .unwrap_or(usize::MAX);
        match shape.kind {
            "message" => self.open_block(
                output_index,
                BlockKind::Text,
                &serde_json::json!({"type": "text", "text": ""}),
            ),
            "function_call" => {
                let entry = self.pending_tools.entry(output_index).or_default();
                if let Some(call_id) = shape.call_id {
                    entry.call_id = call_id.into_owned();
                }
                if let Some(name) = shape.name {
                    entry.name = name.into_owned();
                }
                Vec::new()
            }
            "reasoning" | "compaction" => self.open_block(
                output_index,
                BlockKind::Thinking,
                &serde_json::json!({"type": "thinking", "thinking": ""}),
            ),
            _ => Vec::new(),
        }
    }

    /// The slot a delta's `output_index` addresses.
    fn slot(&self, output_index: usize) -> Option<usize> {
        self.by_output.get(&output_index).copied()
    }

    /// The block's slot — opening it at `output_index` first when the
    /// `done` arrived without an `added`.
    fn slot_or_open(
        &mut self,
        output_index: usize,
        kind: BlockKind,
        start: &Value,
        out: &mut Vec<Out>,
    ) -> usize {
        if let Some(slot) = self.slot(output_index) {
            slot
        } else {
            out.extend(self.open_block(output_index, kind, start));
            self.blocks.len() - 1
        }
    }

    fn on_text_delta(&mut self, data: &str, out: &mut Vec<Out>) {
        #[derive(serde::Deserialize)]
        struct Delta<'a> {
            #[serde(borrow)]
            delta: Option<std::borrow::Cow<'a, str>>,
        }
        let text = serde_json::from_str::<Delta>(data)
            .ok()
            .and_then(|parsed| parsed.delta.map(std::borrow::Cow::into_owned));
        if let Some(text) = text {
            let delta = serde_json::json!({"type": "text_delta", "text": text});
            let output_index = Self::output_index(data);
            if let Some(slot) = self.slot(output_index) {
                self.blocks[slot].text.push_str(&text);
                out.push(Self::delta(slot, &delta));
            }
        }
    }

    fn on_thinking_delta(&mut self, data: &str, out: &mut Vec<Out>) {
        #[derive(serde::Deserialize)]
        struct Delta<'a> {
            #[serde(borrow)]
            delta: Option<std::borrow::Cow<'a, str>>,
        }
        let text = serde_json::from_str::<Delta>(data)
            .ok()
            .and_then(|parsed| parsed.delta.map(std::borrow::Cow::into_owned));
        if let Some(text) = text {
            let delta = serde_json::json!({"type": "thinking_delta", "thinking": text});
            let output_index = Self::output_index(data);
            if let Some(slot) = self.slot(output_index) {
                self.blocks[slot].text.push_str(&text);
                out.push(Self::delta(slot, &delta));
            }
        }
    }

    /// `function_call` argument fragments buffer — the block emits
    /// whole at `done`, never piecemeal.
    fn on_arguments_delta(&mut self, data: &str) {
        #[derive(serde::Deserialize)]
        struct Delta<'a> {
            #[serde(borrow)]
            delta: Option<std::borrow::Cow<'a, str>>,
            #[serde(default)]
            output_index: Option<u64>,
        }
        let Ok(parsed) = serde_json::from_str::<Delta>(data) else {
            return;
        };
        if let Some(text) = parsed.delta {
            let output_index = parsed
                .output_index
                .and_then(|index| usize::try_from(index).ok())
                .unwrap_or(usize::MAX);
            self.pending_tools
                .entry(output_index)
                .or_default()
                .arguments
                .push_str(&text);
        }
    }

    /// An item reached `done` — or was synthesized from the terminal
    /// `response.output`. The item's bytes stay raw on the signature
    /// leg.
    fn complete_item(
        &mut self,
        output_index: u64,
        item: &serde_json::value::RawValue,
        out: &mut Vec<Out>,
    ) {
        let output_index = usize::try_from(output_index).unwrap_or(usize::MAX);
        if !self.done_items.insert(output_index) {
            return;
        }
        let Ok(shape) = serde_json::from_str::<ItemShape>(item.get()) else {
            out.extend(self.on_upstream_failed());
            return;
        };
        match shape.kind {
            "message" => {
                let mut out2 = Vec::new();
                let slot = self.slot_or_open(
                    output_index,
                    BlockKind::Text,
                    &serde_json::json!({"type": "text", "text": ""}),
                    &mut out2,
                );
                // A message that produced no deltas still has content —
                // the done item carries it.
                if self.blocks[slot].text.is_empty()
                    && let Some(parts) = shape.content.as_ref()
                {
                    for part in parts {
                        if part.kind == "output_text"
                            && let Some(text) = part.text.as_ref()
                        {
                            self.blocks[slot].text.push_str(text);
                            out2.push(Self::delta(
                                slot,
                                &serde_json::json!({"type": "text_delta", "text": text}),
                            ));
                        }
                    }
                }
                out2.extend(self.close_block(slot));
                out.extend(out2);
            }
            "function_call" => {
                {
                    let entry = self.pending_tools.entry(output_index).or_default();
                    if let Some(call_id) = shape.call_id {
                        entry.call_id = call_id.into_owned();
                    }
                    if let Some(name) = shape.name {
                        entry.name = name.into_owned();
                    }
                    // The done item's `arguments` is authoritative;
                    // buffered fragments are the fallback.
                    if let Some(arguments) = shape.arguments {
                        entry.arguments = arguments.into_owned();
                    }
                    entry.done = true;
                }
                if self.drain_tools(out).is_err() {
                    out.extend(self.on_upstream_failed());
                }
            }
            kind @ ("reasoning" | "compaction") => {
                let mut out2 = Vec::new();
                let slot = if let Some(slot) = self.slot(output_index) {
                    slot
                } else {
                    out2.extend(self.open_block(
                        output_index,
                        BlockKind::Thinking,
                        &serde_json::json!({"type": "thinking", "thinking": ""}),
                    ));
                    self.blocks.len() - 1
                };
                let kind: &'static str = if kind == "compaction" {
                    "compaction"
                } else {
                    "reasoning"
                };
                // The signature binds the raw item bytes, whitespace and
                // escapes intact.
                let signature = sign_for(self.provider, &self.model, kind, item.get().to_owned());
                out2.push(Self::delta(
                    slot,
                    &serde_json::json!({
                        "type": "signature_delta",
                        "signature": signature,
                    }),
                ));
                self.blocks[slot].signature = Some(signature);
                out2.extend(self.close_block(slot));
                out.extend(out2);
            }
            _ => {}
        }
    }

    /// The terminal event: synthesize completions for output items that
    /// never got a `done` (bytes preserved), drain pending tools in
    /// `output_index` order, close what is open, then `message_delta`
    /// and `message_stop`.
    fn on_terminal(&mut self, event_name: &str, terminal: &Terminal) -> Vec<Out> {
        self.saw_terminal = true;
        let mut out = Vec::new();
        for (position, item) in terminal.response.output.iter().enumerate() {
            if !self.done_items.contains(&position) {
                self.complete_item(u64::try_from(position).unwrap_or(u64::MAX), item, &mut out);
            }
        }
        if self.failed {
            return out;
        }
        // Whatever was still pending completes in index order.
        while let Some((_, mut call)) = self.pending_tools.pop_first() {
            call.done = true;
            if self.emit_tool(&call, &mut out).is_err() {
                out.extend(self.on_upstream_failed());
                return out;
            }
        }
        let slots: Vec<usize> = self.by_output.values().copied().collect();
        for slot in slots {
            out.extend(self.close_block(slot));
        }
        if self
            .blocks
            .iter()
            .any(|block| block.kind == BlockKind::ToolUse)
        {
            self.stop_reason = "tool_use";
        }
        if event_name == "response.incomplete"
            && terminal
                .response
                .incomplete_details
                .as_ref()
                .and_then(|details| details["reason"].as_str())
                == Some("max_output_tokens")
            && self.stop_reason != "tool_use"
        {
            self.stop_reason = "max_tokens";
        }
        self.usage = anthropic_usage(&terminal.response.usage.clone().unwrap_or_default());
        out.push(Out {
            name: "message_delta",
            data: serde_json::json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": self.stop_reason,
                    "stop_sequence": null,
                },
                "usage": self.usage,
            }),
        });
        out.push(Out {
            name: "message_stop",
            data: serde_json::json!({"type": "message_stop"}),
        });
        out
    }

    /// The vendor failed the response, or the stream broke: one `error`
    /// event, never a fabricated `message_stop`.
    fn on_upstream_failed(&mut self) -> Vec<Out> {
        self.failed = true;
        vec![Out {
            name: "error",
            data: serde_json::json!({
                "type": "error",
                "error": {
                    "type": "api_error",
                    "message": "the model provider failed the request",
                },
            }),
        }]
    }

    /// One transport-level failure, same contract as upstream's.
    fn on_failure(&mut self) -> Vec<Out> {
        self.on_upstream_failed()
    }

    /// The final buffered `message` — valid only after `saw_terminal`.
    fn message(&self) -> Value {
        let mut content = Vec::new();
        for block in &self.blocks {
            match block.kind {
                BlockKind::Text => content.push(serde_json::json!({
                    "type": "text",
                    "text": block.text,
                })),
                BlockKind::Thinking => content.push(serde_json::json!({
                    "type": "thinking",
                    "thinking": block.text,
                    "signature": block.signature.clone().unwrap_or_default(),
                })),
                BlockKind::ToolUse => {
                    let input: Value = serde_json::from_str(&block.arguments).unwrap_or_default();
                    content.push(serde_json::json!({
                        "type": "tool_use",
                        "id": block.call_id,
                        "name": block.name,
                        "input": input,
                    }));
                }
            }
        }
        serde_json::json!({
            "id": self.id,
            "type": "message",
            "role": "assistant",
            "model": self.model,
            "content": content,
            "stop_reason": self.stop_reason,
            "stop_sequence": null,
            "usage": self.usage,
        })
    }
}

/// `OpenAI` `usage` to `Anthropic`'s — cached reads subtracted from
/// `input_tokens` and reported as `cache_read_input_tokens`; an absent
/// usage is zeros, never an absent field.
fn anthropic_usage(raw: &Value) -> Value {
    let input = raw["input_tokens"].as_u64().unwrap_or_default();
    let output = raw["output_tokens"].as_u64().unwrap_or_default();
    let cached = raw["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or_default();
    serde_json::json!({
        "input_tokens": input.saturating_sub(cached),
        "output_tokens": output,
        "cache_read_input_tokens": cached,
        "cache_creation_input_tokens": 0,
    })
}

// ---------------------------------------------------------------------------
// The routes
// ---------------------------------------------------------------------------

fn request(core: &Core, body: &Bytes) -> Result<(MessagesRequest, LLMRequest, String), Failure> {
    let request: MessagesRequest = serde_json::from_slice(body)
        .map_err(|_| bad("the request body is not a `POST /v1/messages` request"))?;
    if request.model != core.model.model {
        return Err(bad("the gateway serves only the session's model"));
    }
    if request.messages.is_empty() {
        return Err(bad("`messages` must not be empty"));
    }
    let (llm, instructions) = to_llm_request(core, &request)?;
    Ok((request, llm, instructions))
}

/// `POST /v1/messages`.
pub async fn create(core: &Core, body: Bytes) -> Result<Response<Body>, Failure> {
    let (request, llm, instructions) = request(core, &body)?;
    if request.max_tokens.is_none_or(|max| max == 0) {
        return Err(bad("`max_tokens` is required and must be positive"));
    }
    let wire = to_wire(core, &request, &llm, &instructions)?;
    let upstream_response = stream::post(core, "/responses", wire.into(), true).await?;
    if !upstream_response.status().is_success() {
        return Err(stream::status_failure(&upstream_response));
    }

    if request.stream {
        let source = Box::pin(stream::sse_events(upstream_response.into_body()));
        let translator = Translator::new(core);
        let state = (
            source,
            translator,
            std::collections::VecDeque::<Bytes>::new(),
        );
        let stream = futures_util::stream::try_unfold(
            state,
            |(mut source, mut translator, mut queue)| async move {
                loop {
                    if let Some(bytes) = queue.pop_front() {
                        return Ok(Some((bytes, (source, translator, queue))));
                    }
                    // The terminal event's events are emitted; nothing
                    // upstream says after it matters.
                    if translator.saw_terminal || translator.failed {
                        return Ok(None);
                    }
                    match source.next().await {
                        Some(Ok(event)) => {
                            for out in translator.translate(&event) {
                                queue.push_back(out.to_bytes());
                            }
                        }
                        Some(Err(_error)) => {
                            for out in translator.on_failure() {
                                queue.push_back(out.to_bytes());
                            }
                        }
                        None => {
                            // A stream that ends short of its terminal
                            // event is an interruption, not an EOF.
                            if translator.saw_terminal || translator.failed {
                                return Ok(None);
                            }
                            for out in translator.on_failure() {
                                queue.push_back(out.to_bytes());
                            }
                        }
                    }
                }
            },
        );
        return Ok(super::sse(stream));
    }

    // Buffered: the same machine, its events aggregated into `message`,
    // bound to the request body's own 32 MiB.
    let mut translator = Translator::new(core);
    let mut source = Box::pin(stream::sse_events(upstream_response.into_body()));
    let mut received = 0usize;
    while let Some(event) = source.next().await {
        match event {
            Ok(event) => {
                received = received.saturating_add(event.data.len());
                if received > super::MAX_BODY_BYTES {
                    return Err(upstream(stream::UpstreamFailure::TooLarge));
                }
                translator.translate(&event);
                if translator.failed || translator.saw_terminal {
                    break;
                }
            }
            Err(error) => return Err(upstream(error)),
        }
    }
    if translator.failed {
        return Err(Failure::new(
            StatusCode::BAD_GATEWAY,
            "api_error",
            "the model provider failed the request".to_owned(),
        ));
    }
    if !translator.saw_terminal {
        return Err(Failure::new(
            StatusCode::BAD_GATEWAY,
            "api_error",
            "the model provider's stream ended without completing".to_owned(),
        ));
    }
    let message = translator.message();
    Ok(json(message.to_string().into_bytes()))
}

/// `POST /v1/messages/count_tokens`.
///
/// GPT models count in-process against the embedded vocabulary; Grok
/// counts through `/tokenize-text` and is marked an estimate — neither
/// touches billing.
pub async fn count_tokens(core: &Core, body: Bytes) -> Result<Response<Body>, Failure> {
    let (_request, llm, _instructions) = request(core, &body)?;

    match core.provider {
        ModelProvider::OpenAi => {
            let Some(vocabulary) = aither_core::tokenizer::Vocabulary::for_model(&core.model.model)
            else {
                return Err(Failure::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                    "no embedded vocabulary covers this model".to_owned(),
                ));
            };
            let counted = tokio::task::spawn_blocking(move || vocabulary.count_request(&llm))
                .await
                .map_err(|_| {
                    Failure::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "api_error",
                        "the token count could not run".to_owned(),
                    )
                })?;
            Ok(estimate(&serde_json::json!({ "input_tokens": counted })))
        }
        ModelProvider::Xai => {
            // Normalized input: the conversation's text (the canonical
            // request already carries `system` as a message) plus the
            // tool definitions, never a base64 payload.
            let mut text = String::new();
            for message in llm.messages() {
                text.push_str(message.content());
                text.push('\n');
                for call in message.tool_calls() {
                    text.push_str(&call.name);
                    text.push_str(&call.arguments_json());
                    text.push('\n');
                }
            }
            for definition in llm.tool_definitions() {
                text.push_str(definition.name());
                text.push_str(definition.description());
                text.push_str(definition.arguments_openai_schema_str());
                text.push('\n');
            }
            let body = serde_json::to_vec(&serde_json::json!({
                "model": core.model.model,
                "text": text,
            }))
            .expect("a tokenize request serializes");
            let response = stream::post(core, "/tokenize-text", body.into(), false).await?;
            if !response.status().is_success() {
                return Err(stream::status_failure(&response));
            }
            let bytes = stream::bounded(response.into_body())
                .await
                .map_err(stream::UpstreamFailure::into_failure)?;
            let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| {
                Failure::new(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "the model provider's tokenize answer was malformed".to_owned(),
                )
            })?;
            let Some(count) = parsed["token_ids"].as_array().map(Vec::len) else {
                return Err(Failure::new(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "the model provider's tokenize answer carried no `token_ids`".to_owned(),
                ));
            };
            Ok(estimate(&serde_json::json!({ "input_tokens": count })))
        }
    }
}

/// Both token counters are approximations — `count_request`'s vocabulary
/// and `/tokenize-text` alike — and the header says so.
fn estimate(body: &Value) -> Response<Body> {
    let mut response = json(body.to_string().into_bytes());
    response.headers_mut().insert(
        header::HeaderName::from_static("x-flyco-token-count"),
        header::HeaderValue::from_static("estimate"),
    );
    response
}
