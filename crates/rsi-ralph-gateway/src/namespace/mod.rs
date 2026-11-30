//! Codex's grouped tools, offered upstream as plain functions.
//!
//! Codex sends the tools of each MCP server as one Responses `namespace`
//! tool (`{"type": "namespace", "name": "mcp__hive", "tools": [..]}`) and
//! expects a call to one of them back as a `function_call` naming the tool
//! and its `namespace`. `OpenRouter` drops namespace tools, which leaves the
//! model none of the server's tools. [`flatten`] offers each as a plain
//! function named `<namespace>__<tool>`, and renames the calls already in the
//! input the same way; [`unflatten`] turns a call to such a function back
//! into Codex's form, in a whole response or, through [`Rewriter`], in a
//! stream as it passes.
//!
//! A free-form `custom` tool in a namespace stays `custom`, and its
//! `custom_tool_call`s are named back the same way. A namespace listing a
//! tool that is not an object is refused.

use std::collections::{BTreeMap, BTreeSet};

use axum::body::Bytes;
use serde_json::{Map, Value};

use crate::error::{Error, Result};

/// Joins a namespace and a tool into a plain function name.
pub(crate) const SEPARATOR: &str = "__";

/// Every plain function name [`flatten`] made, with the namespace and tool
/// it stands for. A call is named back only by an exact entry here, so a
/// name that a prefix of another namespace also matches is never split
/// wrongly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flattened {
    names: BTreeMap<String, (String, String)>,
}

impl Flattened {
    /// Whether nothing was flattened.
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The namespace and tool the plain function `name` stands for.
    fn identity(&self, name: &str) -> Option<&(String, String)> {
        self.names.get(name)
    }

    /// Records that `namespace` and `tool` are offered as one plain
    /// function, refusing a name that already means something else: another
    /// namespaced tool, or one of `ordinary`'s functions.
    fn insert(
        &mut self,
        namespace: &str,
        tool: &str,
        ordinary: &BTreeSet<String>,
    ) -> Result<String> {
        let joined = format!("{namespace}{SEPARATOR}{tool}");
        let identity = (namespace.to_owned(), tool.to_owned());
        let clash = ordinary.contains(&joined)
            || self
                .names
                .get(&joined)
                .is_some_and(|seen| *seen != identity);
        if clash {
            return Err(Error::BadRequest(format!(
                "tool {tool} of namespace {namespace} would be offered as {joined}, which names another tool"
            )));
        }
        self.names.insert(joined.clone(), identity);
        Ok(joined)
    }

    /// Records a tool definition the way [`insert`](Self::insert) records a
    /// call, but refuses a second definition under a name already made, even
    /// of the same tool: the model would be offered two schemas for one
    /// callable name.
    fn offer(
        &mut self,
        namespace: &str,
        tool: &str,
        ordinary: &BTreeSet<String>,
    ) -> Result<String> {
        let joined = format!("{namespace}{SEPARATOR}{tool}");
        if self.names.contains_key(&joined) {
            return Err(Error::BadRequest(format!(
                "tool {tool} of namespace {namespace} would be offered as {joined}, which names another tool"
            )));
        }
        self.insert(namespace, tool, ordinary)
    }
}

/// Offers every `namespace` tool in `body` as plain functions and renames
/// the namespaced calls in its `input`, returning what it flattened.
///
/// # Errors
///
/// [`Error::BadRequest`] when two tool definitions would be offered under
/// one name, or a call in the input names a tool other than the one offered
/// under its name.
pub(crate) fn flatten(body: &mut Map<String, Value>) -> Result<Flattened> {
    let mut flattened = Flattened::default();
    let mut ordinary = BTreeSet::new();
    if let Some(Value::Array(tools)) = body.get("tools") {
        for tool in tools {
            if tool.get("type").and_then(Value::as_str) != Some("namespace")
                && let Some(name) = tool.get("name").and_then(Value::as_str)
            {
                ordinary.insert(name.to_owned());
            }
        }
    }
    if let Some(Value::Array(tools)) = body.get_mut("tools") {
        let mut flat = Vec::with_capacity(tools.len());
        for tool in tools.drain(..) {
            if tool.get("type").and_then(Value::as_str) != Some("namespace") {
                flat.push(tool);
                continue;
            }
            let name = tool.get("name").and_then(Value::as_str).unwrap_or("");
            let inner = tool.get("tools").and_then(Value::as_array);
            for member in inner.into_iter().flatten() {
                let Some(member) = member.as_object() else {
                    return Err(Error::BadRequest(format!(
                        "namespace {name} lists a tool that is not an object"
                    )));
                };
                let mut member = member.clone();
                let tool_name = member.get("name").and_then(Value::as_str).unwrap_or("");
                let joined = flattened.offer(name, tool_name, &ordinary)?;
                // A free-form `custom` tool stays one; anything else is a
                // function, as Codex declares its MCP tools.
                if member.get("type").and_then(Value::as_str) != Some("custom") {
                    member.insert("type".into(), "function".into());
                }
                member.insert("name".into(), joined.into());
                flat.push(Value::Object(member));
            }
        }
        *tools = flat;
    }
    if let Some(Value::Array(input)) = body.get_mut("input") {
        for item in input.iter_mut().filter_map(Value::as_object_mut) {
            let Some(Value::String(namespace)) = item.remove("namespace") else {
                continue;
            };
            let tool = item.get("name").and_then(Value::as_str).unwrap_or("");
            let joined = flattened.insert(&namespace, tool, &ordinary)?;
            item.insert("name".into(), joined.into());
        }
    }
    Ok(flattened)
}

/// The call types a flattened tool is called by: a function's, and a
/// free-form `custom` tool's.
const CALLS: [&str; 2] = ["function_call", "custom_tool_call"];

/// Names every call to a flattened tool in `value` back in Codex's form:
/// the tool's own name and its `namespace`.
pub(crate) fn unflatten(value: &mut Value, flattened: &Flattened) {
    match value {
        Value::Object(map) => {
            if map
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| CALLS.contains(&kind))
                && let Some(Value::String(name)) = map.get("name")
                && let Some((namespace, tool)) = flattened.identity(name).cloned()
            {
                map.insert("name".into(), tool.into());
                map.insert("namespace".into(), namespace.into());
            }
            map.values_mut()
                .for_each(|value| unflatten(value, flattened));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|value| unflatten(value, flattened)),
        _ => {}
    }
}

/// [`unflatten`] over a whole JSON body; any other body is returned as it
/// came.
pub(crate) fn unflatten_body(body: Bytes, flattened: &Flattened) -> Bytes {
    if flattened.is_empty() {
        return body;
    }
    match serde_json::from_slice::<Value>(&body) {
        Ok(mut value) => {
            unflatten(&mut value, flattened);
            serde_json::to_vec(&value).map_or(body, Bytes::from)
        }
        Err(_) => body,
    }
}

/// Rewrites a server-sent-event stream line by line, naming flattened calls
/// back as they pass. Only whole lines are rewritten; a partial line waits
/// for the rest.
#[derive(Debug)]
pub(crate) struct Rewriter {
    flattened: Flattened,
    pending: Vec<u8>,
}

impl Rewriter {
    /// A rewriter for what `flattened` holds.
    pub(crate) fn new(flattened: Flattened) -> Self {
        Self {
            flattened,
            pending: Vec::new(),
        }
    }

    /// The rewritten bytes of every line `chunk` completes. With nothing
    /// flattened the chunk passes as it came.
    pub(crate) fn feed(&mut self, chunk: Bytes) -> Bytes {
        if self.flattened.is_empty() {
            return chunk;
        }
        self.pending.extend_from_slice(&chunk);
        let Some(end) = self.pending.iter().rposition(|&b| b == b'\n') else {
            return Bytes::new();
        };
        let lines: Vec<u8> = self.pending.drain(..=end).collect();
        let mut out = Vec::with_capacity(lines.len());
        for line in lines.split_inclusive(|&b| b == b'\n') {
            out.extend_from_slice(&self.line(line));
        }
        Bytes::from(out)
    }

    /// Whatever is left of the stream, rewritten.
    pub(crate) fn finish(&mut self) -> Bytes {
        let rest = std::mem::take(&mut self.pending);
        Bytes::from(self.line(&rest))
    }

    fn line(&self, line: &[u8]) -> Vec<u8> {
        let Ok(text) = std::str::from_utf8(line) else {
            return line.to_vec();
        };
        let Some(data) = text.strip_prefix("data:") else {
            return line.to_vec();
        };
        if !CALLS.iter().any(|call| data.contains(call)) {
            return line.to_vec();
        }
        let Ok(mut event) = serde_json::from_str::<Value>(data.trim()) else {
            return line.to_vec();
        };
        unflatten(&mut event, &self.flattened);
        let ending = &text[text.trim_end_matches(['\r', '\n']).len()..];
        format!("data: {event}{ending}").into_bytes()
    }
}

#[cfg(test)]
mod test;
