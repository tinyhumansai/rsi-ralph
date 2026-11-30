//! Turning a client's request into the request the gateway forwards.
//!
//! [`prepare`] validates the model against the [`PriceTable`], rejects
//! content the run configuration does not support (images, files and
//! audio, which the upstream expands past the reservation), bounds the
//! completion length, pins the provider and its price ceiling, asks
//! the upstream to report cost, and computes the worst-case dollar cost the
//! call reserves before it is sent. Three generation APIs are taken: Chat
//! Completions, Anthropic's Messages (Claude Code) and `OpenAI`'s Responses
//! (Codex), whose grouped `namespace` tools are offered upstream as plain
//! functions ([`crate::namespace`]).

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::namespace;
use crate::price::{ANY_PROVIDER, PriceTable, usd};

/// Prompt-side slack added to the byte count when bounding a call's cost.
/// Bytes over-count tokens for text; the slack covers templates a provider
/// adds around the messages.
pub(crate) const PROMPT_SLACK_TOKENS: u64 = 20_000;

/// Which endpoint a request targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// `/v1/chat/completions`.
    Chat,
    /// `/v1/embeddings`.
    Embeddings,
    /// `/v1/messages`: Anthropic's Messages API.
    Messages,
    /// `/v1/responses`: `OpenAI`'s Responses API.
    Responses,
}

impl Endpoint {
    /// The upstream path below the base URL.
    #[must_use]
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Chat => "chat/completions",
            Self::Embeddings => "embeddings",
            Self::Messages => "messages",
            Self::Responses => "responses",
        }
    }
}

/// Completion-length limits applied to generation requests (`max_tokens`,
/// or `max_output_tokens` for Responses), and the reasoning default for
/// chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Used when the client sets no `max_tokens`.
    pub default_max_tokens: u64,
    /// The largest `max_tokens` the gateway forwards.
    pub max_tokens_cap: u64,
    /// Reasoning effort applied when the client names none, sent both as
    /// `reasoning.effort` and as `reasoning_effort`. Hidden reasoning is
    /// billed as completion tokens, so the default pins it to `low`; `None`
    /// forwards the client's choice untouched.
    pub default_reasoning: Option<&'static str>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            default_max_tokens: 8_192,
            max_tokens_cap: 16_384,
            default_reasoning: Some("low"),
        }
    }
}

/// A request ready to forward.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Prepared {
    /// The rewritten JSON body.
    pub(crate) body: Value,
    /// The model id.
    pub(crate) model: String,
    /// Whether the client asked for a server-sent-event stream.
    pub(crate) stream: bool,
    /// The worst-case cost in dollars.
    pub(crate) reserve_usd: f64,
    /// The namespaced tools offered as plain functions, whose calls the
    /// response must name back in the client's form; empty for every API
    /// but Responses.
    pub(crate) flattened: namespace::Flattened,
}

/// How an upstream takes a provider pin ([`crate::Price::provider`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Routing {
    /// `OpenRouter`'s routing object: `{"only": [..], "allow_fallbacks":
    /// false, "max_price": {..}}`.
    OpenRouter,
    /// A plain allow-list, `"provider": [..]`, as Surplus Intelligence takes
    /// it. It refuses `OpenRouter`'s object, and has no `max_price`: the price
    /// ceilings still bound reservations.
    AllowList,
}

impl Routing {
    /// The form `upstream` (a base URL) takes: an allow-list for Surplus
    /// Intelligence, `OpenRouter`'s object for anything else.
    pub(crate) fn for_upstream(upstream: &str) -> Self {
        // Host names are case-insensitive (RFC 3986).
        let host = upstream
            .split("://")
            .nth(1)
            .unwrap_or(upstream)
            .split(['/', ':'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if host == "surplusintelligence.ai" || host.ends_with(".surplusintelligence.ai") {
            Self::AllowList
        } else {
            Self::OpenRouter
        }
    }
}

/// Validates and rewrites `body` for `endpoint`.
///
/// # Errors
///
/// Returns [`Error::BadRequest`] for a body that is not a JSON object, has no
/// model, lacks the API's messages or input, or carries content the run does
/// not support, and [`Error::UnknownModel`] for a model not in `prices`.
pub(crate) fn prepare(
    endpoint: Endpoint,
    body: Value,
    prices: &PriceTable,
    limits: Limits,
    routing: Routing,
) -> Result<Prepared> {
    let Value::Object(mut map) = body else {
        return Err(Error::BadRequest("body must be a JSON object".into()));
    };
    let model = map
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::BadRequest("missing model".into()))?
        .to_owned();
    let price = prices.get(&model)?;
    let original_bytes = serde_json::to_vec(&map).map_or(0, |bytes| bytes.len()) as u64;
    let prompt_bound = usd(original_bytes + PROMPT_SLACK_TOKENS, price.prompt);
    if price.provider != ANY_PROVIDER {
        let pin = match routing {
            Routing::OpenRouter => json!({
                "only": [price.provider],
                "allow_fallbacks": false,
                "max_price": { "prompt": price.prompt * 1e6, "completion": price.completion * 1e6 },
            }),
            Routing::AllowList => json!([price.provider]),
        };
        map.insert("provider".into(), pin);
    }
    let mut stream = false;
    let mut reserve_usd = prompt_bound;
    let mut flattened = namespace::Flattened::default();
    if endpoint == Endpoint::Messages {
        reject_media(map.get("messages"), "messages", &MESSAGES_MEDIA)?;
        let max_tokens = bounded(map.get("max_tokens"), limits);
        map.insert("max_tokens".into(), json!(max_tokens));
        stream = map.get("stream").and_then(Value::as_bool).unwrap_or(false);
        reserve_usd += usd(max_tokens, price.completion);
    }
    if endpoint == Endpoint::Responses {
        match map.get("input") {
            Some(Value::String(_)) => {}
            input => reject_media(input, "input", &RESPONSES_MEDIA)?,
        }
        let max_tokens = bounded(map.get("max_output_tokens"), limits);
        map.insert("max_output_tokens".into(), json!(max_tokens));
        // The upstream keeps no state between calls: a stored response, or
        // one that continues another, is refused.
        map.insert("store".into(), json!(false));
        flattened = namespace::flatten(&mut map)?;
        stream = map.get("stream").and_then(Value::as_bool).unwrap_or(false);
        reserve_usd += usd(max_tokens, price.completion);
    }
    if endpoint == Endpoint::Chat {
        reject_non_text(map.get("messages"))?;
        let requested = map
            .remove("max_completion_tokens")
            .or_else(|| map.get("max_tokens").cloned())
            .and_then(|v| v.as_u64())
            .unwrap_or(limits.default_max_tokens);
        let max_tokens = requested.clamp(1, limits.max_tokens_cap);
        map.insert("max_tokens".into(), json!(max_tokens));
        map.insert("usage".into(), json!({ "include": true }));
        // OpenRouter reads `reasoning.effort`; OpenAI-compatible upstreams
        // such as Surplus Intelligence read only `reasoning_effort`, and
        // reason at full length without it. Keep an explicit client choice,
        // in either spelling, else the default, and send it in both.
        let client_reasoning = map.get("reasoning").cloned();
        let effort = map
            .remove("reasoning_effort")
            .and_then(|v| v.as_str().map(str::to_owned))
            .or_else(|| {
                client_reasoning
                    .as_ref()
                    .and_then(|r| r.get("effort"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| match client_reasoning {
                None => limits.default_reasoning.map(str::to_owned),
                Some(_) => None,
            });
        if let Some(effort) = effort {
            if client_reasoning.is_none() {
                map.insert("reasoning".into(), json!({ "effort": effort }));
            }
            map.insert("reasoning_effort".into(), json!(effort));
        }
        stream = map.get("stream").and_then(Value::as_bool).unwrap_or(false);
        if stream {
            map.insert("stream_options".into(), json!({ "include_usage": true }));
        }
        reserve_usd += usd(max_tokens, price.completion);
    }
    Ok(Prepared {
        body: Value::Object(map),
        model,
        stream,
        reserve_usd,
        flattened,
    })
}

/// The completion length a Messages or Responses call may take: the
/// client's, else the default, within `1..=` the cap.
fn bounded(requested: Option<&Value>, limits: Limits) -> u64 {
    requested
        .and_then(Value::as_u64)
        .unwrap_or(limits.default_max_tokens)
        .clamp(1, limits.max_tokens_cap)
}

/// The Messages content parts the upstream expands beyond what the request
/// shows, so the prompt reservation cannot bound them: images and documents.
const MESSAGES_MEDIA: [&str; 2] = ["image", "document"];

/// The Responses content parts the upstream expands beyond what the
/// request shows: images, files and audio.
const RESPONSES_MEDIA: [&str; 3] = ["input_image", "input_file", "input_audio"];

/// The Responses items that return a tool's result in their `output`.
const TOOL_OUTPUTS: [&str; 2] = ["function_call_output", "custom_tool_call_output"];

/// Requires `items` to be the API's array of messages or input items with
/// no content part of a `media` type, including the content of a tool
/// result: a Messages `tool_result` block, or the `output` of a Responses
/// `function_call_output` or `custom_tool_call_output`. Text, text tool
/// results, tool calls and reasoning pass; a tool call's arguments are
/// never read as content.
fn reject_media(items: Option<&Value>, field: &str, media: &[&str]) -> Result<()> {
    let Some(items) = items.and_then(Value::as_array) else {
        return Err(Error::BadRequest(format!("requests need a {field} array")));
    };
    for item in items {
        let output = item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| TOOL_OUTPUTS.contains(&kind))
            .then(|| item.get("output"))
            .flatten();
        if has_media(item.get("content"), media) || has_media(output, media) {
            return Err(Error::BadRequest(
                "only text content is supported in this run configuration".into(),
            ));
        }
    }
    Ok(())
}

/// Whether the content parts `parts`, or a `tool_result` among them, hold
/// a part of a `media` type. Text content is not an array, and holds none.
fn has_media(parts: Option<&Value>, media: &[&str]) -> bool {
    parts
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|part| match part.get("type").and_then(Value::as_str) {
            Some(kind) if media.contains(&kind) => true,
            Some("tool_result") => has_media(part.get("content"), media),
            _ => false,
        })
}

fn reject_non_text(messages: Option<&Value>) -> Result<()> {
    let Some(messages) = messages.and_then(Value::as_array) else {
        return Err(Error::BadRequest(
            "chat requests need a messages array".into(),
        ));
    };
    for message in messages {
        if let Some(parts) = message.get("content").and_then(Value::as_array) {
            for part in parts {
                if part.get("type").and_then(Value::as_str) != Some("text") {
                    return Err(Error::BadRequest(
                        "only text content is supported in this run configuration".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod test;
