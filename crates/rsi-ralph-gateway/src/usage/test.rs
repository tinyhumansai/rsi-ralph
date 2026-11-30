//! Unit tests for usage parsing.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use serde_json::json;

use super::{SseUsage, Usage};
use crate::price::{GLM_FLASH, PriceTable};

#[test]
fn reads_reported_cost() {
    let usage = Usage::from_body(
        &json!({"usage": {"cost": 0.0012, "prompt_tokens": 10, "completion_tokens": 3}}),
    );
    assert_eq!(usage.cost, Some(0.0012));
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (10, 3));
    let price = PriceTable::standard().get(GLM_FLASH).unwrap().clone();
    assert_eq!(usage.cost_or_ceiling(&price), Some(0.0012));
}

#[test]
fn prices_tokens_at_the_ceiling_without_a_cost() {
    let usage = Usage::from_body(
        &json!({"usage": {"prompt_tokens": 1_000_000, "completion_tokens": 1_000_000}}),
    );
    let price = PriceTable::standard().get(GLM_FLASH).unwrap().clone();
    assert!((usage.cost_or_ceiling(&price).unwrap() - 1.30).abs() < 1e-9);
    assert_eq!(Usage::from_body(&json!({})).cost_or_ceiling(&price), None);
}

#[test]
fn finds_usage_split_across_stream_chunks() {
    let mut scanner = SseUsage::default();
    scanner.feed(b"data: {\"choices\":[]}\n\ndata: {\"usage\":{\"co");
    scanner.feed(b"st\":0.5,\"prompt_tokens\":4}}\n\n");
    scanner.feed(b"data: [DONE]\n\n");
    let usage = scanner.finish();
    assert_eq!(usage.cost, Some(0.5));
    assert_eq!(usage.prompt_tokens, 4);
}

#[test]
fn reads_a_final_unterminated_event_and_skips_noise() {
    let mut scanner = SseUsage::default();
    scanner.feed(b": keepalive\n\xff\xfe\n");
    scanner.feed(b"data: {\"usage\":{\"cost\":0.1}}");
    assert_eq!(scanner.finish().cost, Some(0.1));
}

#[test]
fn notices_the_first_generated_token_and_not_keepalives() {
    let mut scanner = SseUsage::default();
    scanner.feed(b": OPENROUTER PROCESSING\n\n");
    scanner
        .feed(b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n");
    assert!(!scanner.saw_token());
    scanner.feed(b"data: {\"choices\":[{\"delta\":{\"reasoning\":\"Hm");
    assert!(
        !scanner.saw_token(),
        "an unterminated event is not read yet"
    );
    scanner.feed(b"\"}}]}\n\n");
    assert!(scanner.saw_token());
}

#[test]
fn counts_a_tool_call_delta_as_a_token() {
    let mut scanner = SseUsage::default();
    scanner.feed(
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"f\"}}]}}]}\n",
    );
    assert!(scanner.saw_token());
}

/// The usage block Surplus Intelligence returns, on a buffered response and
/// on the final chunk of a stream with `stream_options.include_usage`.
fn surplus_usage() -> serde_json::Value {
    json!({
        "prompt_tokens": 28831,
        "completion_tokens": 4,
        "total_tokens": 28835,
        "prompt_tokens_details": {"cached_tokens": 28800},
        "completion_tokens_details": {"reasoning_tokens": 0},
        "buyer_cost_micro": 11,
    })
}

#[test]
fn reads_cached_and_reasoning_tokens_from_a_buffered_response() {
    let usage = Usage::from_body(&json!({"choices": [], "usage": surplus_usage()}));
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (28831, 4));
    assert_eq!(usage.cached_tokens, Some(28800));
    assert_eq!(usage.reasoning_tokens, Some(0));
}

#[test]
fn reads_cached_and_reasoning_tokens_from_the_final_stream_chunk() {
    let mut scanner = SseUsage::default();
    scanner.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
    let last = json!({"choices": [], "usage": surplus_usage()});
    scanner.feed(format!("data: {last}\n\ndata: [DONE]\n\n").as_bytes());
    let usage = scanner.finish();
    assert_eq!(usage.cached_tokens, Some(28800));
    assert_eq!(usage.reasoning_tokens, Some(0));
}

#[test]
fn leaves_cached_and_reasoning_tokens_unknown_without_details() {
    let missing =
        Usage::from_body(&json!({"usage": {"prompt_tokens": 10, "completion_tokens": 3}}));
    assert_eq!(
        (missing.cached_tokens, missing.reasoning_tokens),
        (None, None)
    );
    let null = Usage::from_body(&json!({"usage": {
        "prompt_tokens": 10,
        "prompt_tokens_details": {"cached_tokens": null},
        "completion_tokens_details": null,
    }}));
    assert_eq!((null.cached_tokens, null.reasoning_tokens), (None, None));
}

#[test]
fn ignores_cache_and_reasoning_counts_when_pricing_at_the_ceiling() {
    let mut body = json!({"usage": surplus_usage()});
    body["usage"]
        .as_object_mut()
        .unwrap()
        .remove("buyer_cost_micro");
    let plain =
        Usage::from_body(&json!({"usage": {"prompt_tokens": 28831, "completion_tokens": 4}}));
    body["usage"]["prompt_tokens_details"]["cached_tokens"] = json!(28831);
    let price = PriceTable::standard().get(GLM_FLASH).unwrap().clone();
    assert_eq!(
        Usage::from_body(&body).cost_or_ceiling(&price),
        plain.cost_or_ceiling(&price)
    );
}

#[test]
fn reads_buyer_cost_micro_when_cost_is_absent() {
    let usage = Usage::from_body(&json!({"usage": surplus_usage()}));
    let price = PriceTable::standard().get(GLM_FLASH).unwrap().clone();
    assert!((usage.cost.unwrap() - 0.000_011).abs() < 1e-12);
    assert!((usage.cost_or_ceiling(&price).unwrap() - 0.000_011).abs() < 1e-12);
    let float = Usage::from_body(&json!({"usage": {"buyer_cost_micro": 19.5}}));
    assert!((float.cost.unwrap() - 0.000_019_5).abs() < 1e-12);
}

#[test]
fn reads_buyer_cost_micro_from_the_final_stream_chunk() {
    let mut scanner = SseUsage::default();
    scanner.feed(b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n");
    let last = json!({"choices": [], "usage": surplus_usage()});
    scanner.feed(format!("data: {last}\n\ndata: [DONE]\n\n").as_bytes());
    let cost = scanner.finish().cost.unwrap();
    assert!((cost - 0.000_011).abs() < 1e-12);
}

#[test]
fn prefers_cost_over_buyer_cost_micro() {
    let usage = Usage::from_body(&json!({"usage": {"cost": 0.5, "buyer_cost_micro": 19}}));
    assert_eq!(usage.cost, Some(0.5));
}

#[test]
fn ignores_an_unusable_buyer_cost_micro() {
    for bad in [json!(-3), json!(-0.5), json!("19"), json!(null)] {
        let usage =
            Usage::from_body(&json!({"usage": {"prompt_tokens": 1, "buyer_cost_micro": bad}}));
        assert_eq!(usage.cost, None, "{bad}");
    }
}

#[test]
fn reads_anthropic_messages_usage_with_its_cache_counts() {
    let usage = Usage::from_body(&json!({"type": "message", "usage": {
        "input_tokens": 10, "output_tokens": 7,
        "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5,
    }}));
    // Anthropic counts cached input apart from `input_tokens`.
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (115, 7));
    assert_eq!(usage.cached_tokens, Some(100));
    assert_eq!(usage.reasoning_tokens, None);
}

#[test]
fn joins_a_messages_stream_split_between_start_and_delta() {
    let mut scanner = SseUsage::default();
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 40, "output_tokens": 1}}});
    let delta =
        json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}});
    let end = json!({"type": "message_delta", "usage": {"output_tokens": 25}});
    for event in [start, delta, end] {
        scanner.feed(format!("event: x\ndata: {event}\n\n").as_bytes());
    }
    assert!(scanner.saw_token());
    let usage = scanner.finish();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 25));
}

#[test]
fn a_messages_stream_broken_before_its_final_usage_has_no_known_cost() {
    let mut scanner = SseUsage::default();
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 40, "output_tokens": 1}}});
    let delta =
        json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}});
    for event in [start, delta] {
        scanner.feed(format!("data: {event}\n\n").as_bytes());
    }
    let usage = scanner.finish();
    // The opening counts are kept for the meter, but settle nothing.
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (40, 1));
    assert!(!usage.seen);
    let price = PriceTable::standard().get(GLM_FLASH).unwrap().clone();
    assert_eq!(usage.cost_or_ceiling(&price), None);
    // Nor does a cost the opening report carries.
    let mut costed = SseUsage::default();
    let start = json!({"type": "message_start", "message": {"usage": {"input_tokens": 40, "output_tokens": 1, "cost": 0.0001}}});
    costed.feed(format!("data: {start}\n\n").as_bytes());
    let usage = costed.finish();
    assert_eq!(usage.cost, None);
    assert_eq!(usage.cost_or_ceiling(&price), None);
    // A final report still settles by its own cost.
    let mut done = SseUsage::default();
    let end = json!({"type": "message_delta", "usage": {"output_tokens": 25, "cost": 0.0002}});
    done.feed(format!("data: {start}\n\ndata: {end}\n\n").as_bytes());
    assert_eq!(done.finish().cost_or_ceiling(&price), Some(0.0002));
}

#[test]
fn an_empty_messages_delta_is_not_a_token() {
    let mut scanner = SseUsage::default();
    let empty = json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": ""}});
    let signature = json!({"type": "content_block_delta", "delta": {"type": "signature_delta", "signature": "s"}});
    scanner.feed(format!("data: {empty}\n\ndata: {signature}\n\n").as_bytes());
    assert!(!scanner.saw_token());
    let input = json!({"type": "content_block_delta", "delta": {"type": "input_json_delta", "partial_json": "{"}});
    scanner.feed(format!("data: {input}\n\n").as_bytes());
    assert!(scanner.saw_token());
    let mut thinking = SseUsage::default();
    let thought = json!({"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "hm"}});
    thinking.feed(format!("data: {thought}\n\n").as_bytes());
    assert!(thinking.saw_token());
}

#[test]
fn reads_responses_usage_from_a_body_and_its_completed_event() {
    let usage = json!({
        "input_tokens": 30, "output_tokens": 12,
        "input_tokens_details": {"cached_tokens": 8},
        "output_tokens_details": {"reasoning_tokens": 4},
        "cost": 0.002,
    });
    let body = Usage::from_body(&json!({"object": "response", "usage": usage}));
    assert_eq!((body.prompt_tokens, body.completion_tokens), (30, 12));
    assert_eq!(
        (body.cached_tokens, body.reasoning_tokens),
        (Some(8), Some(4))
    );
    assert_eq!(body.cost, Some(0.002));
    let mut scanner = SseUsage::default();
    let created = json!({"type": "response.created", "response": {"usage": null}});
    let text = json!({"type": "response.output_text.delta", "delta": "ok"});
    let done = json!({"type": "response.completed", "response": {"usage": usage}});
    scanner.feed(format!("data: {created}\n\n").as_bytes());
    assert!(!scanner.saw_token());
    scanner.feed(format!("data: {text}\n\ndata: {done}\n\n").as_bytes());
    assert!(scanner.saw_token());
    assert_eq!(scanner.finish(), body);
}

#[test]
fn an_empty_responses_delta_is_not_a_token() {
    let mut scanner = SseUsage::default();
    let empty = json!({"type": "response.output_text.delta", "delta": ""});
    let args = json!({"type": "response.function_call_arguments.delta", "delta": "{\""});
    scanner.feed(format!("data: {empty}\n\n").as_bytes());
    assert!(!scanner.saw_token());
    scanner.feed(format!("data: {args}\n\n").as_bytes());
    assert!(scanner.saw_token());
}
