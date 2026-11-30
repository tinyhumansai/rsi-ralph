//! Unit tests for request preparation.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::json;

use super::{Endpoint, Limits, PROMPT_SLACK_TOKENS, Routing, prepare};
use crate::error::Error;
use crate::price::{ANY_PROVIDER, EMBEDDING, GLM_FLASH, Price, PriceTable, usd};

fn chat(body: serde_json::Value) -> Result<super::Prepared, Error> {
    prepare(
        Endpoint::Chat,
        body,
        &PriceTable::standard(),
        Limits::default(),
        Routing::OpenRouter,
    )
}

#[test]
fn pins_the_provider_and_price_ceiling() {
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": "hi"}]})).unwrap();
    assert_eq!(prepared.body["provider"]["only"], json!(["z-ai"]));
    assert_eq!(prepared.body["provider"]["allow_fallbacks"], json!(false));
    assert!(
        (prepared.body["provider"]["max_price"]["completion"]
            .as_f64()
            .unwrap()
            - 1.0)
            .abs()
            < 1e-9
    );
    assert_eq!(prepared.body["usage"], json!({"include": true}));
}

#[test]
fn any_provider_leaves_routing_to_the_upstream() {
    let mut prices = PriceTable::new();
    prices.insert(
        "reasoning",
        Price {
            prompt: 0.3e-6,
            completion: 1.2e-6,
            provider: ANY_PROVIDER.to_owned(),
        },
    );
    let prepared = prepare(
        Endpoint::Chat,
        json!({"model": "reasoning", "messages": [{"role": "user", "content": "hi"}]}),
        &prices,
        Limits::default(),
        Routing::OpenRouter,
    )
    .unwrap();
    assert!(prepared.body.get("provider").is_none(), "{}", prepared.body);
    assert_eq!(prepared.body["usage"], json!({"include": true}));
    assert!(prepared.reserve_usd > 0.0);
}

#[test]
fn defaults_and_clamps_max_tokens() {
    let prepared = chat(json!({"model": GLM_FLASH, "messages": []})).unwrap();
    assert_eq!(prepared.body["max_tokens"], json!(8192));
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [], "max_tokens": 999_999})).unwrap();
    assert_eq!(prepared.body["max_tokens"], json!(16384));
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [], "max_completion_tokens": 100})).unwrap();
    assert_eq!(prepared.body["max_tokens"], json!(100));
    assert!(prepared.body.get("max_completion_tokens").is_none());
}

#[test]
fn reserves_the_worst_case_cost() {
    let body = json!({"model": GLM_FLASH, "messages": [], "max_tokens": 1000});
    let bytes = serde_json::to_vec(&body).unwrap().len() as u64;
    let prepared = chat(body).unwrap();
    let expected = usd(bytes + PROMPT_SLACK_TOKENS, 0.30e-6) + usd(1000, 1.0e-6);
    assert!((prepared.reserve_usd - expected).abs() < 1e-12);
    assert!(!prepared.stream);
}

#[test]
fn asks_streams_to_report_usage() {
    let prepared = chat(json!({"model": GLM_FLASH, "messages": [], "stream": true})).unwrap();
    assert!(prepared.stream);
    assert_eq!(
        prepared.body["stream_options"],
        json!({"include_usage": true})
    );
}

#[test]
fn accepts_text_parts_and_rejects_images() {
    let text = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": [{"type": "text", "text": "a"}]}]});
    chat(text).unwrap();
    let image = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:"}}]}]});
    assert!(matches!(chat(image).unwrap_err(), Error::BadRequest(_)));
}

#[test]
fn rejects_malformed_requests() {
    assert!(matches!(chat(json!([])).unwrap_err(), Error::BadRequest(_)));
    assert!(matches!(
        chat(json!({"messages": []})).unwrap_err(),
        Error::BadRequest(_)
    ));
    assert!(matches!(
        chat(json!({"model": GLM_FLASH})).unwrap_err(),
        Error::BadRequest(_)
    ));
    assert!(matches!(
        chat(json!({"model": "x/y", "messages": []})).unwrap_err(),
        Error::UnknownModel(_)
    ));
}

#[test]
fn embeddings_reserve_prompt_side_only() {
    let prepared = prepare(
        Endpoint::Embeddings,
        json!({"model": EMBEDDING, "input": "hello"}),
        &PriceTable::standard(),
        Limits::default(),
        Routing::OpenRouter,
    )
    .unwrap();
    assert!(prepared.body.get("max_tokens").is_none());
    assert_eq!(prepared.body["provider"]["only"], json!(["openai"]));
    assert!(prepared.reserve_usd < 0.001);
    assert_eq!(Endpoint::Embeddings.path(), "embeddings");
    assert_eq!(Endpoint::Chat.path(), "chat/completions");
}

#[test]
fn pins_reasoning_effort_unless_the_client_chose() {
    let prepared = chat(json!({"model": GLM_FLASH, "messages": []})).unwrap();
    assert_eq!(prepared.body["reasoning"], json!({"effort": "low"}));
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [], "reasoning_effort": "high"})).unwrap();
    assert_eq!(prepared.body["reasoning"], json!({"effort": "high"}));
    assert_eq!(prepared.body["reasoning_effort"], json!("high"));
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [], "reasoning": {"enabled": false}})).unwrap();
    assert_eq!(prepared.body["reasoning"], json!({"enabled": false}));
    let none = Limits {
        default_reasoning: None,
        ..Limits::default()
    };
    let prepared = prepare(
        Endpoint::Chat,
        json!({"model": GLM_FLASH, "messages": []}),
        &PriceTable::standard(),
        none,
        Routing::OpenRouter,
    )
    .unwrap();
    assert!(prepared.body.get("reasoning").is_none());
}

#[test]
fn sends_the_reasoning_effort_in_both_spellings() {
    // OpenRouter reads `reasoning.effort`; other OpenAI-compatible upstreams
    // (Surplus Intelligence among them) read only `reasoning_effort` and
    // reason at full length without it.
    let prepared = chat(json!({"model": GLM_FLASH, "messages": []})).unwrap();
    assert_eq!(prepared.body["reasoning"], json!({"effort": "low"}));
    assert_eq!(prepared.body["reasoning_effort"], json!("low"));
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [], "reasoning": {"effort": "medium"}}))
            .unwrap();
    assert_eq!(prepared.body["reasoning"], json!({"effort": "medium"}));
    assert_eq!(prepared.body["reasoning_effort"], json!("medium"));
    let prepared =
        chat(json!({"model": GLM_FLASH, "messages": [], "reasoning": {"enabled": false}})).unwrap();
    assert!(
        prepared.body.get("reasoning_effort").is_none(),
        "{}",
        prepared.body
    );
}

#[test]
fn an_allow_list_upstream_gets_the_provider_as_a_list() {
    let prepared = prepare(
        Endpoint::Chat,
        json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": "hi"}]}),
        &PriceTable::standard(),
        Limits::default(),
        Routing::AllowList,
    )
    .unwrap();
    assert_eq!(prepared.body["provider"], json!(["z-ai"]));
}

#[test]
fn surplus_intelligence_is_an_allow_list_upstream() {
    assert_eq!(
        Routing::for_upstream("https://api.surplusintelligence.ai/v1"),
        Routing::AllowList
    );
    assert_eq!(
        Routing::for_upstream("HTTPS://API.SurplusIntelligence.AI:443/v1"),
        Routing::AllowList
    );
    assert_eq!(
        Routing::for_upstream("https://notsurplusintelligence.ai/v1"),
        Routing::OpenRouter
    );
    assert_eq!(
        Routing::for_upstream("https://openrouter.ai/api/v1"),
        Routing::OpenRouter
    );
    assert_eq!(
        Routing::for_upstream("http://127.0.0.1:9/v1"),
        Routing::OpenRouter
    );
}

fn api(endpoint: Endpoint, body: serde_json::Value) -> Result<super::Prepared, Error> {
    prepare(
        endpoint,
        body,
        &PriceTable::standard(),
        Limits::default(),
        Routing::OpenRouter,
    )
}

#[test]
fn bounds_and_reserves_a_messages_call_with_tool_blocks() {
    let body = json!({
        "model": GLM_FLASH,
        "max_tokens": 1_000_000,
        "stream": true,
        "messages": [
            {"role": "user", "content": "go"},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "f", "input": {}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]},
        ],
    });
    let prepared = api(Endpoint::Messages, body).unwrap();
    let cap = Limits::default().max_tokens_cap;
    assert_eq!(prepared.body["max_tokens"], json!(cap));
    assert!(prepared.stream);
    assert_eq!(prepared.body["provider"]["only"], json!(["z-ai"]));
    // Chat-only rewrites stay off the Messages body.
    for chat_only in ["usage", "reasoning", "reasoning_effort", "stream_options"] {
        assert!(prepared.body.get(chat_only).is_none(), "{chat_only}");
    }
    assert!(prepared.reserve_usd >= usd(cap, 1.0e-6));
    assert!(prepared.flattened.is_empty());
    assert_eq!(Endpoint::Messages.path(), "messages");
    // Without a length, the default applies.
    let short = api(
        Endpoint::Messages,
        json!({"model": GLM_FLASH, "messages": []}),
    )
    .unwrap();
    assert_eq!(
        short.body["max_tokens"],
        json!(Limits::default().default_max_tokens)
    );
    assert!(!short.stream);
}

#[test]
fn refuses_a_messages_call_without_messages_or_with_an_image() {
    let missing = api(Endpoint::Messages, json!({"model": GLM_FLASH})).unwrap_err();
    assert!(
        matches!(missing, Error::BadRequest(ref m) if m.contains("messages array")),
        "{missing}"
    );
    let image = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": [
        {"type": "image", "source": {"type": "base64", "data": "x"}}
    ]}]});
    assert!(matches!(
        api(Endpoint::Messages, image),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    // An image inside a tool result is refused too.
    let nested = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": "t", "content": [
            {"type": "image", "source": {"type": "base64", "data": "x"}}
        ]}
    ]}]});
    assert!(matches!(
        api(Endpoint::Messages, nested),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    // So is a document, which the upstream expands past the reservation.
    let document = json!({"model": GLM_FLASH, "messages": [{"role": "user", "content": [
        {"type": "document", "source": {"type": "url", "url": "https://example.org/a.pdf"}}
    ]}]});
    assert!(matches!(
        api(Endpoint::Messages, document),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    // A text tool result, in either form, and tool input that looks like an
    // image both pass.
    let text = json!({"model": GLM_FLASH, "messages": [
        {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t", "name": "f", "input": {"type": "image"}}
        ]},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": [{"type": "text", "text": "ok"}]}
        ]},
    ]});
    api(Endpoint::Messages, text).unwrap();
}

#[test]
fn prepares_a_responses_call_statelessly_with_flat_tools() {
    let body = json!({
        "model": GLM_FLASH,
        "store": true,
        "stream": true,
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]}],
        "tools": [{"type": "namespace", "name": "mcp__hive", "tools": [{"type": "function", "name": "read_file"}]}],
    });
    let prepared = api(Endpoint::Responses, body).unwrap();
    assert_eq!(prepared.body["store"], json!(false));
    assert_eq!(
        prepared.body["max_output_tokens"],
        json!(Limits::default().default_max_tokens)
    );
    assert_eq!(prepared.body["tools"][0]["name"], "mcp__hive__read_file");
    assert!(!prepared.flattened.is_empty());
    assert!(prepared.stream);
    assert_eq!(Endpoint::Responses.path(), "responses");
    // A plain string input passes, and the client's length is bounded.
    let text = api(
        Endpoint::Responses,
        json!({"model": GLM_FLASH, "input": "hi", "max_output_tokens": 0}),
    )
    .unwrap();
    assert_eq!(text.body["max_output_tokens"], json!(1));
}

#[test]
fn refuses_a_responses_call_without_input_or_with_an_image() {
    let missing = api(Endpoint::Responses, json!({"model": GLM_FLASH})).unwrap_err();
    assert!(
        matches!(missing, Error::BadRequest(ref m) if m.contains("input array")),
        "{missing}"
    );
    let image = json!({"model": GLM_FLASH, "input": [{"role": "user", "content": [
        {"type": "input_image", "image_url": "data:x"}
    ]}]});
    assert!(matches!(
        api(Endpoint::Responses, image),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    // So is an image a tool returned; a text tool output passes.
    let output = |output: serde_json::Value| {
        json!({"model": GLM_FLASH, "input": [
            {"type": "function_call_output", "call_id": "c", "output": output}
        ]})
    };
    let nested = output(json!([{"type": "input_image", "image_url": "data:x"}]));
    assert!(matches!(
        api(Endpoint::Responses, nested),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    // A custom tool's output and a file are held to the same rule.
    let custom = json!({"model": GLM_FLASH, "input": [
        {"type": "custom_tool_call_output", "call_id": "c", "output": [
            {"type": "input_image", "image_url": "data:x"}
        ]}
    ]});
    assert!(matches!(
        api(Endpoint::Responses, custom),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    let file = json!({"model": GLM_FLASH, "input": [{"role": "user", "content": [
        {"type": "input_file", "file_url": "https://example.org/large.pdf"}
    ]}]});
    assert!(matches!(
        api(Endpoint::Responses, file),
        Err(Error::BadRequest(ref m)) if m.contains("only text")
    ));
    api(
        Endpoint::Responses,
        json!({"model": GLM_FLASH, "input": [
            {"type": "custom_tool_call_output", "call_id": "c", "output": "ok"}
        ]}),
    )
    .unwrap();
    api(Endpoint::Responses, output(json!("ok"))).unwrap();
    api(
        Endpoint::Responses,
        output(json!([{"type": "input_text", "text": "ok"}])),
    )
    .unwrap();
}

#[test]
fn refuses_a_responses_call_whose_tools_would_share_a_name() {
    let clash = json!({"model": GLM_FLASH, "input": "hi", "tools": [
        {"type": "function", "name": "mcp__hive__read_file"},
        {"type": "namespace", "name": "mcp__hive", "tools": [{"type": "function", "name": "read_file"}]},
    ]});
    assert!(matches!(
        api(Endpoint::Responses, clash),
        Err(Error::BadRequest(ref m)) if m.contains("names another tool")
    ));
}
