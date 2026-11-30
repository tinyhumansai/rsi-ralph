//! Flattening Codex's namespace tools and naming their calls back.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use serde_json::json;

fn codex_body() -> Map<String, Value> {
    let body = json!({
        "model": "openai/gpt-5.6-luna",
        "tools": [
            {"type": "function", "name": "read_mcp_resource", "parameters": {}},
            {"type": "namespace", "name": "mcp__hive", "description": "the hive",
             "tools": [
                {"type": "function", "name": "read_file", "description": "read",
                 "parameters": {"type": "object"}},
                {"type": "function", "name": "hivemind_post", "parameters": {}},
             ]},
        ],
        "input": [
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "go"}]},
            {"type": "function_call", "namespace": "mcp__hive", "name": "read_file",
             "arguments": "{}", "call_id": "c1"},
            {"type": "function_call_output", "call_id": "c1", "output": "x"},
        ],
    });
    let Value::Object(map) = body else {
        unreachable!("the fixture is an object")
    };
    map
}

#[test]
fn namespace_tools_become_plain_functions_and_calls_are_renamed() {
    let mut body = codex_body();
    let flattened = flatten(&mut body).unwrap();
    assert_eq!(
        flattened.identity("mcp__hive__read_file"),
        Some(&("mcp__hive".to_owned(), "read_file".to_owned()))
    );
    // An ordinary function is not a flattened one.
    assert_eq!(flattened.identity("read_mcp_resource"), None);
    let names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "read_mcp_resource",
            "mcp__hive__read_file",
            "mcp__hive__hivemind_post"
        ]
    );
    let read = &body["tools"][1];
    assert_eq!(read["type"], "function");
    assert_eq!(read["description"], "read");
    assert_eq!(read["parameters"], json!({"type": "object"}));
    let call = &body["input"][1];
    assert_eq!(call["name"], "mcp__hive__read_file");
    assert!(call.get("namespace").is_none());
    // Everything else is left alone.
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][2]["output"], "x");
}

#[test]
fn a_body_without_namespaces_is_unchanged() {
    let Value::Object(mut body) =
        json!({"tools": [{"type": "function", "name": "f"}], "input": "hi"})
    else {
        unreachable!("the fixture is an object")
    };
    let before = body.clone();
    assert!(flatten(&mut body).unwrap().is_empty());
    assert_eq!(body, before);
}

#[test]
fn a_namespace_seen_only_in_the_input_is_still_remembered() {
    let Value::Object(mut body) = json!({"input": [
        {"type": "function_call", "namespace": "mcp__x", "name": "t", "call_id": "c"}
    ]}) else {
        unreachable!("the fixture is an object")
    };
    let flattened = flatten(&mut body).unwrap();
    assert_eq!(
        flattened.identity("mcp__x__t"),
        Some(&("mcp__x".to_owned(), "t".to_owned()))
    );
    assert_eq!(body["input"][0]["name"], "mcp__x__t");
}

/// What flattening one namespace's `tools` records.
fn flattened(namespace: &str, tools: &[&str]) -> Flattened {
    let tools: Vec<Value> = tools
        .iter()
        .map(|name| json!({"type": "function", "name": name}))
        .collect();
    let Value::Object(mut body) =
        json!({"tools": [{"type": "namespace", "name": namespace, "tools": tools}]})
    else {
        unreachable!("the fixture is an object")
    };
    flatten(&mut body).unwrap()
}

#[test]
fn a_namespace_that_prefixes_another_names_each_call_back_exactly() {
    let Value::Object(mut body) = json!({"tools": [
        {"type": "namespace", "name": "mcp__a", "tools": [{"type": "function", "name": "run"}]},
        {"type": "namespace", "name": "mcp__a__b", "tools": [{"type": "function", "name": "run"}]},
    ]}) else {
        unreachable!("the fixture is an object")
    };
    let flattened = flatten(&mut body).unwrap();
    let mut response = json!({"output": [
        {"type": "function_call", "name": "mcp__a__b__run"},
        {"type": "function_call", "name": "mcp__a__run"},
    ]});
    unflatten(&mut response, &flattened);
    assert_eq!(response["output"][0]["namespace"], "mcp__a__b");
    assert_eq!(response["output"][0]["name"], "run");
    assert_eq!(response["output"][1]["namespace"], "mcp__a");
    assert_eq!(response["output"][1]["name"], "run");
}

#[test]
fn tools_that_would_share_a_name_are_refused() {
    let refused = |body: Value| {
        let Value::Object(mut body) = body else {
            unreachable!("the fixture is an object")
        };
        match flatten(&mut body) {
            Err(Error::BadRequest(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    };
    // Two namespaced tools joined into one name.
    let twins = refused(json!({"tools": [
        {"type": "namespace", "name": "mcp__a", "tools": [{"type": "function", "name": "b__run"}]},
        {"type": "namespace", "name": "mcp__a__b", "tools": [{"type": "function", "name": "run"}]},
    ]}));
    assert!(twins.contains("mcp__a__b__run"), "{twins}");
    // A namespaced tool joined into an ordinary function's name.
    let ordinary = refused(json!({"tools": [
        {"type": "function", "name": "mcp__a__run"},
        {"type": "namespace", "name": "mcp__a", "tools": [{"type": "function", "name": "run"}]},
    ]}));
    assert!(ordinary.contains("names another tool"), "{ordinary}");
    // A call in the input is held to the same rule.
    let input = refused(json!({
        "tools": [{"type": "function", "name": "mcp__a__run"}],
        "input": [{"type": "function_call", "namespace": "mcp__a", "name": "run", "call_id": "c"}],
    }));
    assert!(input.contains("mcp__a__run"), "{input}");
    // The same namespaced tool defined twice, with differing schemas.
    let repeated = refused(json!({"tools": [
        {"type": "namespace", "name": "mcp__a", "tools": [
            {"type": "function", "name": "run", "parameters": {"type": "object"}},
            {"type": "function", "name": "run", "parameters": {"type": "string"}},
        ]},
    ]}));
    assert!(repeated.contains("mcp__a__run"), "{repeated}");
    // The same tool offered and called again is no clash.
    let Value::Object(mut again) = json!({
        "tools": [{"type": "namespace", "name": "mcp__a", "tools": [{"type": "function", "name": "run"}]}],
        "input": [{"type": "function_call", "namespace": "mcp__a", "name": "run", "call_id": "c"}],
    }) else {
        unreachable!("the fixture is an object")
    };
    flatten(&mut again).unwrap();
}

#[test]
fn calls_to_flattened_functions_are_named_back() {
    let namespaces = flattened("mcp__hive", &["write_file"]);
    let mut response = json!({"output": [
        {"type": "function_call", "name": "mcp__hive__write_file", "arguments": "{}"},
        {"type": "function_call", "name": "read_mcp_resource", "arguments": "{}"},
        {"type": "message", "name": "mcp__hive__not_a_call"},
    ]});
    unflatten(&mut response, &namespaces);
    assert_eq!(response["output"][0]["name"], "write_file");
    assert_eq!(response["output"][0]["namespace"], "mcp__hive");
    assert_eq!(response["output"][1]["name"], "read_mcp_resource");
    assert!(response["output"][1].get("namespace").is_none());
    assert_eq!(response["output"][2]["name"], "mcp__hive__not_a_call");
}

#[test]
fn a_whole_body_is_rewritten_only_when_namespaces_were_flattened() {
    let namespaces = flattened("mcp__hive", &["read_file"]);
    let body =
        Bytes::from(r#"{"output":[{"type":"function_call","name":"mcp__hive__read_file"}]}"#);
    let rewritten: Value =
        serde_json::from_slice(&unflatten_body(body.clone(), &namespaces)).unwrap();
    assert_eq!(rewritten["output"][0]["name"], "read_file");
    assert_eq!(unflatten_body(body.clone(), &Flattened::default()), body);
    let text = Bytes::from("not json");
    assert_eq!(unflatten_body(text.clone(), &namespaces), text);
}

#[test]
fn a_stream_is_rewritten_line_by_line_across_chunks() {
    let mut rewriter = Rewriter::new(flattened("mcp__hive", &["read_file"]));
    let event = r#"data: {"type":"response.output_item.done","item":{"type":"function_call","name":"mcp__hive__read_file"}}"#;
    let (first, second) = event.split_at(40);
    // A partial line waits for the rest.
    assert_eq!(rewriter.feed(Bytes::from(first.to_owned())), Bytes::new());
    let out = rewriter.feed(Bytes::from(format!("{second}\n\nevent: done\n")));
    let text = String::from_utf8(out.to_vec()).unwrap();
    let mut lines = text.lines();
    let data: Value =
        serde_json::from_str(lines.next().unwrap().strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(data["item"]["name"], "read_file");
    assert_eq!(data["item"]["namespace"], "mcp__hive");
    assert_eq!(lines.next(), Some(""));
    assert_eq!(lines.next(), Some("event: done"));
    // Lines with no call, broken JSON and non-UTF-8 pass as they came.
    let plain = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n";
    assert_eq!(rewriter.feed(Bytes::from(plain)), Bytes::from(plain));
    let broken = "data: {\"function_call\n";
    assert_eq!(rewriter.feed(Bytes::from(broken)), Bytes::from(broken));
    let binary = Bytes::from_static(b"\xff\xfe\n");
    assert_eq!(rewriter.feed(binary.clone()), binary);
    // An unterminated last line comes out at the finish.
    assert_eq!(rewriter.feed(Bytes::from("data: [DONE]")), Bytes::new());
    assert_eq!(rewriter.finish(), Bytes::from("data: [DONE]"));
}

#[test]
fn a_stream_with_no_namespaces_passes_untouched() {
    let mut rewriter = Rewriter::new(Flattened::default());
    let chunk = Bytes::from("data: {\"type\":\"function_call\",\"name\":\"a__b\"}");
    assert_eq!(rewriter.feed(chunk.clone()), chunk);
    assert_eq!(rewriter.finish(), Bytes::new());
}

#[test]
fn a_namespaced_custom_tool_stays_custom_and_its_calls_are_named_back() {
    let Value::Object(mut body) = json!({
        "tools": [{"type": "namespace", "name": "editor", "tools": [
            {"type": "custom", "name": "patch", "format": {"type": "text"}},
            {"name": "untyped"},
        ]}],
        "input": [{"type": "custom_tool_call", "namespace": "editor", "name": "patch",
                   "input": "diff", "call_id": "c"}],
    }) else {
        unreachable!("the fixture is an object")
    };
    let flattened = flatten(&mut body).unwrap();
    assert_eq!(body["tools"][0]["type"], "custom");
    assert_eq!(body["tools"][0]["name"], "editor__patch");
    assert_eq!(body["tools"][0]["format"], json!({"type": "text"}));
    assert_eq!(body["tools"][1]["type"], "function");
    assert_eq!(body["input"][0]["name"], "editor__patch");
    let mut response = json!({"output": [
        {"type": "custom_tool_call", "name": "editor__patch", "input": "diff"}
    ]});
    unflatten(&mut response, &flattened);
    assert_eq!(response["output"][0]["name"], "patch");
    assert_eq!(response["output"][0]["namespace"], "editor");
    // A streamed custom call is named back too.
    let mut rewriter = Rewriter::new(flattened);
    let line = "data: {\"item\":{\"type\":\"custom_tool_call\",\"name\":\"editor__patch\"}}\n";
    let out = String::from_utf8(rewriter.feed(Bytes::from(line)).to_vec()).unwrap();
    let event: Value = serde_json::from_str(out.trim().strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(event["item"]["namespace"], "editor");
}

#[test]
fn a_namespace_listing_a_tool_that_is_not_an_object_is_refused() {
    let Value::Object(mut body) =
        json!({"tools": [{"type": "namespace", "name": "n", "tools": [1]}]})
    else {
        unreachable!("the fixture is an object")
    };
    match flatten(&mut body) {
        Err(Error::BadRequest(message)) => assert!(message.contains("not an object"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}
