use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::Config;

#[derive(Debug, Clone)]
pub struct Alias {
    pub namespace: String,
    pub name: String,
}

#[derive(Debug, Default)]
pub struct CompatLog {
    pub flattened: Vec<String>,
    pub stubbed: Vec<String>,
    pub restored: usize,
    pub dropped: Vec<String>,
}

#[derive(Debug)]
pub struct CompatResult {
    pub body: Value,
    pub alias: HashMap<String, Alias>,
    pub log: CompatLog,
}

fn is_obj(v: &Value) -> bool {
    v.is_object()
}

pub fn join_tool_name(ns: &str, name: &str) -> String {
    if ns.is_empty() {
        return name.to_string();
    }
    let trimmed_ns = ns.trim_end_matches('_');
    let trimmed_name = name.trim_start_matches('_');
    format!("{}__{}", trimmed_ns, trimmed_name)
}

// ---------------------------------------------------------------------------
// Compat: request rewrite
// ---------------------------------------------------------------------------

fn web_search_stub() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), json!("web_search"));
    m.insert("description".into(), json!("Search the web"));
    m.insert("strict".into(), json!(true));
    m.insert(
        "parameters".into(),
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query" }
            },
            "required": ["query"]
        }),
    );
    m
}

struct FlattenCtx<'a> {
    out: Vec<Value>,
    seen: HashSet<String>,
    alias: &'a mut HashMap<String, Alias>,
    log: &'a mut CompatLog,
    strip: HashSet<&'static str>,
}

fn flatten_tools(
    tools: &[Value],
    alias: &mut HashMap<String, Alias>,
    log: &mut CompatLog,
    config: &Config,
) -> Vec<Value> {
    let mut ctx = FlattenCtx {
        out: Vec::new(),
        seen: HashSet::new(),
        alias,
        log,
        strip: HashSet::from(["type", "tools", "namespace", "defer_loading", "function"]),
    };

    fn emit(ctx: &mut FlattenCtx, wire: &str, fn_obj: &Map<String, Value>, why: &str) {
        if ctx.seen.contains(wire) {
            ctx.log
                .dropped
                .push(format!("{} \"{}\" (name collision)", why, wire));
            return;
        }
        ctx.seen.insert(wire.to_string());
        let mut entry = fn_obj.clone();
        entry.insert("type".into(), json!("function"));
        ctx.out.push(Value::Object(entry));
    }

    fn walk(tool: &Value, ns: Option<&str>, depth: usize, ctx: &mut FlattenCtx, config: &Config) {
        if !is_obj(tool) || depth > 8 {
            return;
        }

        let obj = tool.as_object().unwrap();
        let tool_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        // 1. namespace envelope -> recurse children
        if tool_type == "namespace" {
            let ns_name = obj
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(ns.unwrap_or(""))
                .to_string();
            let children: Vec<&Value> = obj
                .get("tools")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().collect())
                .unwrap_or_default();
            for child in &children {
                walk(child, Some(&ns_name), depth + 1, ctx, config);
            }
            ctx.log.flattened.push(format!(
                "namespace \"{}\" -> {} child tool(s)",
                ns_name,
                children.len()
            ));
            return;
        }

        // 2. web_search -> synthesize stub
        if tool_type == "web_search" {
            if config.web_search_mode == "drop" {
                ctx.log.dropped.push("web_search (drop)".into());
                return;
            }
            if !ctx.seen.contains("web_search") {
                let stub = web_search_stub();
                emit(ctx, "web_search", &stub, "web_search");
                ctx.log.stubbed.push("web_search".into());
            }
            return;
        }

        // 3. plain function tool
        let has_name = obj.get("name").and_then(|v| v.as_str()).is_some();
        let has_params = obj.contains_key("parameters");
        let has_fn = obj.get("function").is_some_and(is_obj);

        if tool_type == "function" || (has_name && (has_params || has_fn)) || has_fn {
            let inner = obj.get("function").filter(|v| is_obj(v));
            let inner = inner.and_then(|v| v.as_object());

            // Drill down double-nesting
            let inner = if let Some(i) = inner {
                if i.get("function").is_some_and(is_obj) {
                    i.get("function").and_then(|v| v.as_object())
                } else {
                    Some(i)
                }
            } else {
                None
            };

            let mut fn_obj: Map<String, Value> = inner.cloned().unwrap_or_default();

            // Copy non-stripped keys from the outer tool
            for (k, v) in obj {
                if !ctx.strip.contains(k.as_str()) {
                    fn_obj.insert(k.clone(), v.clone());
                }
            }

            // Hard guarantee against double-nesting
            fn_obj.remove("function");
            fn_obj.remove("type");

            let raw = fn_obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if raw.is_empty() {
                ctx.log.dropped.push("function tool with no name".into());
                return;
            }

            let wire = match ns {
                Some(prefix) if !prefix.is_empty() => join_tool_name(prefix, &raw),
                _ => raw.clone(),
            };

            fn_obj.insert("name".into(), json!(wire));

            if config.fill_tool_strict && !fn_obj.contains_key("strict") {
                fn_obj.insert("strict".into(), json!(true));
            }

            emit(ctx, &wire, &fn_obj, "function");

            if let Some(prefix) = ns.filter(|p| !p.is_empty()) {
                ctx.alias.insert(
                    wire.clone(),
                    Alias {
                        namespace: prefix.to_string(),
                        name: raw,
                    },
                );
            }
            return;
        }

        // 4. everything else
        if !tool_type.is_empty() {
            ctx.log.dropped.push(format!("type \"{}\"", tool_type));
        }
    }

    for tool in tools {
        walk(tool, None, 0, &mut ctx, config);
    }
    ctx.out
}

fn reverse_index(
    alias: &HashMap<String, Alias>,
) -> (HashMap<String, String>, HashMap<String, Option<String>>) {
    let mut by_ns_name: HashMap<String, String> = HashMap::new();
    let mut by_name: HashMap<String, Option<String>> = HashMap::new();

    for (wire, entry) in alias {
        let key = format!("{}\x00{}", entry.namespace, entry.name);
        by_ns_name.insert(key, wire.clone());

        let existing = by_name.get(&entry.name);
        match existing {
            None => {
                by_name.insert(entry.name.clone(), Some(wire.clone()));
            }
            Some(Some(_)) => {
                by_name.insert(entry.name.clone(), None); // collision -> ambiguous
            }
            Some(None) => {}
        }
    }
    (by_ns_name, by_name)
}

fn rewrite_input(node: &mut Value, alias: &HashMap<String, Alias>, depth: usize) {
    if depth > 12 || alias.is_empty() {
        return;
    }

    if let Some(arr) = node.as_array_mut() {
        for item in arr.iter_mut() {
            rewrite_input(item, alias, depth + 1);
        }
        return;
    }

    if !is_obj(node) {
        return;
    }

    let obj = node.as_object_mut().unwrap();

    let type_str = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

    if type_str == "function_call"
        && let Some(name) = obj.get("name").and_then(|v| v.as_str())
    {
        let name = name.to_string();
        let (by_ns_name, by_name) = reverse_index(alias);

        let ns_raw = obj.get("namespace").and_then(|v| v.as_str());
        let ns = ns_raw.filter(|s| !s.is_empty() && *s != "functions");

        let joined = if let Some(prefix) = ns {
            join_tool_name(prefix, &name)
        } else {
            name.clone()
        };

        let wire: Option<String> = if let Some(prefix) = ns {
            let key = format!("{}\x00{}", prefix, name);
            by_ns_name.get(&key).cloned().or_else(|| {
                if alias.contains_key(&joined) {
                    Some(joined.clone())
                } else {
                    None
                }
            })
        } else {
            by_name.get(&name).cloned().flatten().or_else(|| {
                if alias.contains_key(&name) {
                    Some(name.clone())
                } else {
                    None
                }
            })
        };

        if let Some(w) = wire {
            obj.insert("name".into(), json!(w));
            obj.remove("namespace");
        }
        return;
    }

    // Recurse into all values
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some(v) = obj.get_mut(&k) {
            rewrite_input(v, alias, depth + 1);
        }
    }
}

fn remap_tool_choice(
    choice: &Value,
    alias: &HashMap<String, Alias>,
    _log: &mut CompatLog,
) -> Value {
    if alias.is_empty() || choice.is_null() {
        return choice.clone();
    }

    // String choice
    if let Some(s) = choice.as_str() {
        if s == "auto" || s == "none" || s == "required" {
            return choice.clone();
        }
        let (_, by_name) = reverse_index(alias);
        let wire = by_name.get(s).cloned().flatten().or_else(|| {
            if alias.contains_key(s) {
                Some(s.to_string())
            } else {
                None
            }
        });

        if let Some(w) = wire {
            return json!(w);
        }
        return choice.clone();
    }

    if !is_obj(choice) {
        return choice.clone();
    }

    let obj = choice.as_object().unwrap();
    let tool_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let inner = obj
        .get("function")
        .filter(|v| is_obj(v))
        .and_then(|v| v.as_object());
    let raw = obj
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| inner.and_then(|i| i.get("name")).and_then(|v| v.as_str()))
        .unwrap_or("");

    if tool_type == "function" && !raw.is_empty() {
        let (by_ns_name, by_name) = reverse_index(alias);
        let ns = obj.get("namespace").and_then(|v| v.as_str());

        let wire: Option<String> = ns
            .and_then(|prefix| {
                let key = format!("{}\x00{}", prefix, raw);
                by_ns_name.get(&key).cloned()
            })
            .or_else(|| {
                if alias.contains_key(raw) {
                    Some(raw.to_string())
                } else {
                    None
                }
            })
            .or_else(|| by_name.get(raw).cloned().flatten());

        if let Some(w) = wire {
            let mut out = obj.clone();
            out.insert("type".into(), json!("function"));
            out.insert("name".into(), json!(&w));
            out.remove("namespace");
            if let Some(inner_obj) = inner {
                let mut fi = inner_obj.clone();
                fi.insert("name".into(), json!(&w));
                out.insert("function".into(), Value::Object(fi));
            }
            return Value::Object(out);
        }
        return choice.clone();
    }

    choice.clone()
}

// llama.cpp's /v1/responses classifier (tools/server/server-chat.cpp) only
// recognizes a "reasoning" input item when summary is an actual JSON array,
// so {"summary": null} or a missing summary falls through to
// "Cannot determine type of 'item'". Codex CLI sends summary: null whenever
// reasoning summaries are disabled, which is the default for many models.
// Normalize a missing or null summary to [] so the item classifies as
// reasoning, and drop reasoning items left with neither summary nor content:
// upstream converts those to no-op chat messages, while reasoning items with
// an empty content array are rejected with "item['content'] is not an array".
fn sanitize_reasoning_items(input: &mut Value, log: &mut CompatLog) {
    let arr = match input.as_array_mut() {
        Some(a) => a,
        None => return,
    };

    let mut kept: Vec<Value> = Vec::with_capacity(arr.len());
    let mut dropped = 0usize;
    let mut normalized = 0usize;

    for mut item in arr.drain(..) {
        let is_reasoning = item
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(|v| v.as_str())
            == Some("reasoning");

        if is_reasoning {
            let mut has_summary = false;
            if let Some(obj) = item.as_object_mut() {
                // The classifier requires summary to exist and be an array,
                // so a missing or null summary must both become [].
                let needs_summary = obj.get("summary").map(|v| !v.is_array()).unwrap_or(true);
                if needs_summary {
                    obj.insert("summary".into(), json!([]));
                    normalized += 1;
                }
                has_summary = obj
                    .get("summary")
                    .map(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                    .unwrap_or(false);
            }
            let has_content = item
                .get("content")
                .map(|v| v.as_array().is_some_and(|a| !a.is_empty()))
                .unwrap_or(false);
            if !has_summary && !has_content {
                dropped += 1;
                continue;
            }
        }
        kept.push(item);
    }

    arr.extend(kept);

    if normalized > 0 {
        log.flattened.push(format!(
            "normalized {} reasoning item(s) with missing or null summary",
            normalized
        ));
    }
    if dropped > 0 {
        log.dropped
            .push(format!("{} empty reasoning item(s)", dropped));
    }
}

fn hoist_system_messages(body: &mut Value) {
    let target_key = if body.get("input").and_then(|v| v.as_array()).is_some() {
        "input"
    } else if body.get("messages").and_then(|v| v.as_array()).is_some() {
        "messages"
    } else {
        return;
    };

    let target = body
        .as_object_mut()
        .and_then(|o| o.get_mut(target_key))
        .and_then(|v| v.as_array_mut());

    let target = match target {
        Some(t) => t,
        None => return,
    };

    let mut system_msgs = Vec::new();
    let mut other_msgs = Vec::new();

    for msg in target.iter() {
        let role = msg.get("role").and_then(|v| v.as_str());
        if role == Some("system") || role == Some("developer") {
            system_msgs.push(msg.clone());
        } else {
            other_msgs.push(msg.clone());
        }
    }

    if !system_msgs.is_empty() {
        target.clear();
        target.extend(system_msgs);
        target.extend(other_msgs);
    }
}

pub fn compat_request(body: &Value, config: &Config) -> CompatResult {
    let mut alias = HashMap::new();
    let mut log = CompatLog::default();
    let mut out = body.as_object().cloned().unwrap_or_default();

    if let Some(tools) = body.get("tools").and_then(|v| v.as_array())
        && !tools.is_empty()
    {
        let flat = flatten_tools(tools, &mut alias, &mut log, config);
        if flat.is_empty() {
            out.remove("tools");
        } else {
            out.insert("tools".into(), Value::Array(flat));
        }
    }

    if !alias.is_empty()
        && let Some(input) = out.get_mut("input")
    {
        rewrite_input(input, &alias, 0);
    }

    if out.contains_key("tool_choice") {
        let tc = out["tool_choice"].clone();
        let remapped = remap_tool_choice(&tc, &alias, &mut log);
        out.insert("tool_choice".into(), remapped);
    }

    // Sanitize reasoning input items (llama.cpp rejects summary: null)
    if let Some(input) = out.get_mut("input") {
        sanitize_reasoning_items(input, &mut log);
    }

    // Hoist system messages
    let mut out_val = Value::Object(out);
    hoist_system_messages(&mut out_val);

    CompatResult {
        body: out_val,
        alias,
        log,
    }
}

// ---------------------------------------------------------------------------
// Compat: response restore
// ---------------------------------------------------------------------------

pub fn restore_function_call_names(
    node: &mut Value,
    alias: &HashMap<String, Alias>,
    depth: usize,
) -> usize {
    if alias.is_empty() || depth > 12 {
        return 0;
    }

    if let Some(arr) = node.as_array_mut() {
        let mut n = 0;
        for item in arr.iter_mut() {
            n += restore_function_call_names(item, alias, depth + 1);
        }
        return n;
    }

    if !is_obj(node) {
        return 0;
    }

    let obj = node.as_object_mut().unwrap();
    let mut n = 0;

    let tool_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let call_like = tool_type == "function_call"
        || tool_type.starts_with("response.function_call")
        || obj.contains_key("arguments")
        || obj.contains_key("call_id")
        || obj.contains_key("item_id");

    let mut restored_name: Option<String> = None;

    if call_like
        && let Some(name) = obj.get("name").and_then(|v| v.as_str()).map(String::from)
        && let Some(hit) = alias.get(&name)
    {
        obj.insert("name".into(), json!(hit.name.clone()));
        obj.insert("namespace".into(), json!(hit.namespace.clone()));
        restored_name = Some(hit.name.clone());
        n += 1;
    }

    if let Some(fn_obj) = obj.get("function").filter(|v| is_obj(v)).cloned()
        && let Some(fn_name) = fn_obj.get("name").and_then(|v| v.as_str())
        && let Some(hit) = alias.get(fn_name)
        && restored_name.as_deref() != Some(hit.name.as_str())
    {
        let mut new_fn = fn_obj.as_object().unwrap().clone();
        new_fn.insert("name".into(), json!(hit.name));
        obj.insert("function".into(), Value::Object(new_fn));
        obj.insert("namespace".into(), json!(hit.namespace));
        n += 1;
    }

    // Recurse into all values
    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some(v) = obj.get_mut(&k) {
            n += restore_function_call_names(v, alias, depth + 1);
        }
    }
    n
}

pub fn patch_usage_deep(node: &mut Value, depth: usize) {
    if depth > 12 {
        return;
    }

    if let Some(arr) = node.as_array_mut() {
        for item in arr.iter_mut() {
            patch_usage_deep(item, depth + 1);
        }
        return;
    }

    if !is_obj(node) {
        return;
    }

    let obj = node.as_object_mut().unwrap();

    let looks_like_usage = (obj.contains_key("input_tokens") || obj.contains_key("prompt_tokens"))
        && (obj.contains_key("output_tokens") || obj.contains_key("completion_tokens"));

    if looks_like_usage
        && obj
            .get("output_tokens_details")
            .map(|v| v.is_null())
            .unwrap_or(true)
    {
        let legacy = obj.get("output_token_details").filter(|v| is_obj(v));
        let r = legacy
            .and_then(|v| v.get("reasoning_tokens"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        obj.insert(
            "output_tokens_details".into(),
            json!({ "reasoning_tokens": r }),
        );
    }

    let keys: Vec<String> = obj.keys().cloned().collect();
    for k in keys {
        if let Some(v) = obj.get_mut(&k) {
            patch_usage_deep(v, depth + 1);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    fn cfg() -> Config {
        Config {
            ollama_url: "http://localhost:11434".into(),
            upstream_api_key: String::new(),
            testing: false,
            responses_path_re: Regex::new("/v1/responses/?$").unwrap(),
            web_search_mode: "stub".into(),
            fill_tool_strict: true,
            compat_log: true,
        }
    }

    fn alias_a_x() -> HashMap<String, Alias> {
        let mut alias = HashMap::new();
        alias.insert(
            "a__x".into(),
            Alias {
                namespace: "a".into(),
                name: "x".into(),
            },
        );
        alias
    }

    fn flatten_json(
        tools: &Value,
        config: &Config,
    ) -> (Vec<Value>, HashMap<String, Alias>, CompatLog) {
        let mut alias = HashMap::new();
        let mut log = CompatLog::default();
        let out = flatten_tools(tools.as_array().unwrap(), &mut alias, &mut log, config);
        (out, alias, log)
    }

    // -- helpers --------------------------------------------------------------

    #[test]
    fn join_tool_name_prefixes_and_trims_underscores() {
        assert_eq!(join_tool_name("web", "search"), "web__search");
        assert_eq!(join_tool_name("", "search"), "search");
        assert_eq!(join_tool_name("web_", "_search"), "web__search");
    }

    // -- flatten_tools --------------------------------------------------------

    #[test]
    fn flatten_namespace_prefixes_children_and_records_alias() {
        let tools = json!([
            {
                "type": "namespace",
                "name": "web",
                "tools": [
                    { "type": "function", "name": "search",
                      "parameters": { "type": "object", "properties": {} } }
                ]
            }
        ]);
        let (out, alias, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("web__search"));
        assert_eq!(out[0]["type"], json!("function"));
        assert_eq!(out[0]["strict"], json!(true));
        let a = alias.get("web__search").unwrap();
        assert_eq!(a.namespace, "web");
        assert_eq!(a.name, "search");
        assert_eq!(
            log.flattened.join("; "),
            "namespace \"web\" -> 1 child tool(s)"
        );
    }

    #[test]
    fn flatten_chat_style_and_double_nested_function_are_unwrapped() {
        let tools = json!([
            { "type": "function", "function": { "name": "a", "parameters": {} } },
            { "type": "function", "function": { "function": { "name": "b", "parameters": {} } } }
        ]);
        let (out, alias, _) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["name"], json!("a"));
        assert!(out[0].get("function").is_none());
        assert_eq!(out[1]["name"], json!("b"));
        assert!(out[1].get("function").is_none());
        assert_eq!(out[0]["strict"], json!(true));
        assert!(alias.is_empty());
    }

    #[test]
    fn flatten_typeless_tool_strips_defer_loading() {
        let tools = json!([{ "name": "x", "parameters": {}, "defer_loading": true }]);
        let (out, _, _) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("x"));
        assert!(out[0].get("defer_loading").is_none());
    }

    #[test]
    fn web_search_is_stubbed_once() {
        let tools = json!([{ "type": "web_search" }, { "type": "web_search" }]);
        let (out, _, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("web_search"));
        assert_eq!(out[0]["type"], json!("function"));
        assert_eq!(out[0]["strict"], json!(true));
        assert_eq!(
            out[0]["parameters"]["properties"]["query"]["type"],
            json!("string")
        );
        assert_eq!(log.stubbed.join(","), "web_search");
        assert!(log.dropped.is_empty());
    }

    #[test]
    fn web_search_dropped_in_drop_mode() {
        let mut config = cfg();
        config.web_search_mode = "drop".into();
        let tools = json!([{ "type": "web_search" }]);
        let (out, _, log) = flatten_json(&tools, &config);
        assert!(out.is_empty());
        assert_eq!(log.dropped.join(","), "web_search (drop)");
    }

    #[test]
    fn duplicate_wire_name_drops_second_tool() {
        let tools = json!([
            { "name": "dup", "parameters": {} },
            { "name": "dup", "parameters": {} }
        ]);
        let (out, _, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(log.dropped.len(), 1);
        assert!(log.dropped[0].contains("name collision"));
    }

    #[test]
    fn nameless_function_and_unknown_type_are_dropped() {
        let tools = json!([
            { "type": "function", "parameters": {} },
            { "type": "custom_tool", "name": "x" }
        ]);
        let (out, _, log) = flatten_json(&tools, &cfg());
        assert!(out.is_empty());
        assert_eq!(
            log.dropped.join("; "),
            "function tool with no name; type \"custom_tool\""
        );
    }

    #[test]
    fn strict_is_filled_only_when_enabled_and_absent() {
        let tools = json!([
            { "name": "x", "parameters": {} },
            { "name": "y", "parameters": {}, "strict": false }
        ]);

        let (out, _, _) = flatten_json(&tools, &cfg());
        assert_eq!(out[0]["strict"], json!(true));
        assert_eq!(out[1]["strict"], json!(false));

        let mut config = cfg();
        config.fill_tool_strict = false;
        let (out, _, _) = flatten_json(&tools, &config);
        assert!(out[0].get("strict").is_none());
        assert_eq!(out[1]["strict"], json!(false));
    }

    #[test]
    fn nested_namespace_prefixes_with_innermost_name() {
        let tools = json!([
            { "type": "namespace", "name": "a", "tools": [
                { "type": "namespace", "name": "b", "tools": [
                    { "name": "x", "parameters": {} }
                ]}
            ]}
        ]);
        let (out, alias, log) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("b__x"));
        let a = alias.get("b__x").unwrap();
        assert_eq!(a.namespace, "b");
        assert_eq!(a.name, "x");
        assert_eq!(log.flattened.len(), 2);
    }

    #[test]
    fn unnamed_namespace_leaves_child_names_unprefixed() {
        let tools = json!([{ "type": "namespace", "tools": [{ "name": "x", "parameters": {} }] }]);
        let (out, alias, _) = flatten_json(&tools, &cfg());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("x"));
        assert!(alias.is_empty());
    }

    // -- reverse_index --------------------------------------------------------

    #[test]
    fn reverse_index_flags_ambiguous_bare_names() {
        let mut alias = HashMap::new();
        alias.insert(
            "a__x".into(),
            Alias {
                namespace: "a".into(),
                name: "x".into(),
            },
        );
        alias.insert(
            "b__x".into(),
            Alias {
                namespace: "b".into(),
                name: "x".into(),
            },
        );
        alias.insert(
            "a__y".into(),
            Alias {
                namespace: "a".into(),
                name: "y".into(),
            },
        );
        let (by_ns_name, by_name) = reverse_index(&alias);
        assert_eq!(by_ns_name.get("a\x00x").unwrap(), "a__x");
        assert_eq!(by_name.get("x"), Some(&None));
        assert_eq!(by_name.get("y").and_then(|v| v.as_deref()), Some("a__y"));
    }

    // -- rewrite_input --------------------------------------------------------

    #[test]
    fn rewrite_input_joins_matching_namespace() {
        let alias = alias_a_x();
        let mut input = json!([
            { "type": "function_call", "name": "x", "namespace": "a", "arguments": "{}" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["name"], json!("a__x"));
        assert!(input[0].get("namespace").is_none());
        assert_eq!(input[0]["arguments"], json!("{}"));
    }

    #[test]
    fn rewrite_input_resolves_bare_name_and_functions_namespace() {
        let alias = alias_a_x();
        let mut input = json!([
            { "type": "function_call", "name": "x" },
            { "type": "function_call", "name": "x", "namespace": "functions" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["name"], json!("a__x"));
        assert_eq!(input[1]["name"], json!("a__x"));
        assert!(input[1].get("namespace").is_none());
    }

    #[test]
    fn rewrite_input_leaves_ambiguous_or_unknown_names_alone() {
        let mut alias = HashMap::new();
        alias.insert(
            "a__x".into(),
            Alias {
                namespace: "a".into(),
                name: "x".into(),
            },
        );
        alias.insert(
            "b__x".into(),
            Alias {
                namespace: "b".into(),
                name: "x".into(),
            },
        );
        let mut input = json!([
            { "type": "function_call", "name": "x" },
            { "type": "function_call", "name": "x", "namespace": "zzz" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["name"], json!("x"));
        assert!(input[0].get("namespace").is_none());
        assert_eq!(input[1]["name"], json!("x"));
        assert_eq!(input[1]["namespace"], json!("zzz"));
    }

    #[test]
    fn rewrite_input_recurses_into_nested_content() {
        let alias = alias_a_x();
        let mut input = json!([
            { "type": "message", "role": "user",
              "content": [{ "type": "input_text", "text": "hi" }] },
            { "type": "function_call", "name": "x", "namespace": "a" }
        ]);
        rewrite_input(&mut input, &alias, 0);
        assert_eq!(input[0]["content"][0]["text"], json!("hi"));
        assert_eq!(input[1]["name"], json!("a__x"));
    }

    #[test]
    fn rewrite_input_is_noop_without_alias() {
        let mut input = json!([{ "type": "function_call", "name": "x", "namespace": "a" }]);
        rewrite_input(&mut input, &HashMap::new(), 0);
        assert_eq!(input[0]["name"], json!("x"));
        assert_eq!(input[0]["namespace"], json!("a"));
    }

    // -- remap_tool_choice ----------------------------------------------------

    #[test]
    fn remap_tool_choice_string_forms() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        assert_eq!(
            remap_tool_choice(&json!("auto"), &alias, &mut log),
            json!("auto")
        );
        assert_eq!(
            remap_tool_choice(&json!("x"), &alias, &mut log),
            json!("a__x")
        );
        assert_eq!(
            remap_tool_choice(&json!("nope"), &alias, &mut log),
            json!("nope")
        );
        assert_eq!(
            remap_tool_choice(&json!("x"), &HashMap::new(), &mut log),
            json!("x")
        );
    }

    #[test]
    fn remap_tool_choice_object_with_namespace() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let choice = json!({ "type": "function", "name": "x", "namespace": "a" });
        let out = remap_tool_choice(&choice, &alias, &mut log);
        assert_eq!(out["name"], json!("a__x"));
        assert_eq!(out["type"], json!("function"));
        assert!(out.get("namespace").is_none());
    }

    #[test]
    fn remap_tool_choice_object_with_function_member() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let choice = json!({ "type": "function", "function": { "name": "x" } });
        let out = remap_tool_choice(&choice, &alias, &mut log);
        assert_eq!(out["name"], json!("a__x"));
        assert_eq!(out["function"]["name"], json!("a__x"));
    }

    #[test]
    fn remap_tool_choice_passthrough_when_unmatched() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let choice = json!({ "type": "function", "name": "nope" });
        assert_eq!(remap_tool_choice(&choice, &alias, &mut log), choice);
    }

    // -- sanitize_reasoning_items -----------------------------------------------

    #[test]
    fn reasoning_null_summary_is_normalized_when_kept() {
        let mut input = json!([
            { "type": "reasoning", "id": "rs1", "summary": null,
              "content": [{ "type": "reasoning_text", "text": "t" }] },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }
        ]);
        let mut log = CompatLog::default();
        sanitize_reasoning_items(&mut input, &mut log);
        assert_eq!(input.as_array().unwrap().len(), 2);
        assert_eq!(input[0]["type"], json!("reasoning"));
        assert_eq!(input[0]["summary"], json!([]));
        assert!(log.dropped.is_empty());
    }

    #[test]
    fn empty_reasoning_items_are_dropped() {
        let mut input = json!([
            { "type": "reasoning", "summary": null },
            { "type": "reasoning" },
            { "type": "reasoning", "summary": [] },
            { "type": "reasoning", "summary": [], "content": [] },
            { "type": "message", "role": "user", "content": "hi" }
        ]);
        let mut log = CompatLog::default();
        sanitize_reasoning_items(&mut input, &mut log);
        assert_eq!(input.as_array().unwrap().len(), 1);
        assert_eq!(input[0]["type"], json!("message"));
        assert_eq!(log.dropped.join(","), "4 empty reasoning item(s)");
    }

    #[test]
    fn reasoning_with_summary_or_content_is_kept() {
        let mut input = json!([
            { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "thinking" }] },
            { "type": "reasoning", "summary": null, "content": [{ "type": "reasoning_text", "text": "t" }] },
            { "type": "reasoning", "content": [{ "type": "reasoning_text", "text": "t" }] }
        ]);
        let mut log = CompatLog::default();
        sanitize_reasoning_items(&mut input, &mut log);
        assert_eq!(input.as_array().unwrap().len(), 3);
        assert!(log.dropped.is_empty());
        // The third item had no summary key at all; it must gain an empty
        // array so upstream's classifier recognizes it as reasoning.
        assert_eq!(input[2]["summary"], json!([]));
    }

    #[test]
    fn sanitize_reasoning_leaves_other_types_untouched() {
        let mut input = json!([
            { "type": "function_call", "name": "x", "arguments": "{}" },
            { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] }
        ]);
        let mut log = CompatLog::default();
        sanitize_reasoning_items(&mut input, &mut log);
        assert_eq!(input.as_array().unwrap().len(), 2);
        assert!(log.dropped.is_empty());
        assert!(log.flattened.is_empty());
    }

    // -- hoist_system_messages --------------------------------------------------

    #[test]
    fn hoist_moves_system_and_developer_to_front() {
        let mut body = json!({
            "input": [
                { "role": "user", "content": "hi" },
                { "role": "system", "content": "s1" },
                { "role": "assistant", "content": "yo" },
                { "role": "developer", "content": "s2" }
            ]
        });
        hoist_system_messages(&mut body);
        let roles: Vec<&str> = body["input"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["system", "developer", "user", "assistant"]);
    }

    #[test]
    fn hoist_prefers_input_and_leaves_messages_untouched() {
        let mut body = json!({
            "input": [
                { "role": "user", "content": "a" },
                { "role": "system", "content": "s" }
            ],
            "messages": [
                { "role": "user", "content": "a" },
                { "role": "system", "content": "s" }
            ]
        });
        hoist_system_messages(&mut body);
        assert_eq!(body["input"][0]["role"], json!("system"));
        assert_eq!(body["messages"][0]["role"], json!("user"));
    }

    #[test]
    fn hoist_applies_to_messages_when_no_input() {
        let mut body = json!({
            "messages": [
                { "role": "user", "content": "a" },
                { "role": "system", "content": "s" }
            ]
        });
        hoist_system_messages(&mut body);
        assert_eq!(body["messages"][0]["role"], json!("system"));
    }

    #[test]
    fn hoist_noop_without_target_or_system_role() {
        let mut body = json!({ "model": "m" });
        hoist_system_messages(&mut body);
        assert_eq!(body["model"], json!("m"));

        let mut body = json!({ "input": [{ "role": "user", "content": "a" }] });
        hoist_system_messages(&mut body);
        assert_eq!(body["input"][0]["role"], json!("user"));
    }

    // -- compat_request ---------------------------------------------------------

    #[test]
    fn compat_request_end_to_end() {
        let body = json!({
            "model": "m",
            "input": [
                { "type": "message", "role": "user", "content": "hi" },
                { "type": "function_call", "name": "search", "namespace": "web", "arguments": "{}" },
                { "role": "system", "content": "instructions" }
            ],
            "tool_choice": "search",
            "tools": [
                { "type": "namespace", "name": "web", "tools": [
                    { "name": "search",
                      "parameters": { "type": "object", "properties": { "q": { "type": "string" } } } }
                ]}
            ]
        });
        let r = compat_request(&body, &cfg());
        let tools = r.body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], json!("web__search"));
        assert_eq!(r.body["input"][0]["role"], json!("system"));
        assert_eq!(r.body["input"][1]["type"], json!("message"));
        assert_eq!(r.body["input"][2]["name"], json!("web__search"));
        assert!(r.body["input"][2].get("namespace").is_none());
        assert_eq!(r.body["tool_choice"], json!("web__search"));
        assert!(r.alias.contains_key("web__search"));
    }

    #[test]
    fn compat_request_removes_tools_key_when_everything_dropped() {
        let body = json!({ "input": [], "tools": [{ "type": "custom_tool" }] });
        let r = compat_request(&body, &cfg());
        assert!(r.body.get("tools").is_none());
        assert_eq!(r.log.dropped.join(","), "type \"custom_tool\"");
    }

    // -- restore_function_call_names ---------------------------------------------

    #[test]
    fn restore_function_call_name_and_namespace() {
        let alias = alias_a_x();
        let mut node = json!({ "type": "function_call", "name": "a__x", "arguments": "{}" });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["name"], json!("x"));
        assert_eq!(node["namespace"], json!("a"));
    }

    #[test]
    fn restore_nested_output_items() {
        let alias = alias_a_x();
        let mut node = json!({
            "output": [
                { "type": "message", "role": "assistant",
                  "content": [{ "type": "output_text", "text": "hi" }] },
                { "type": "response.function_call_arguments.done", "item_id": "fc1", "name": "a__x" }
            ]
        });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["output"][1]["name"], json!("x"));
        assert_eq!(node["output"][1]["namespace"], json!("a"));
    }

    #[test]
    fn restore_skips_function_member_when_outer_already_restored() {
        let alias = alias_a_x();
        let mut node =
            json!({ "type": "function_call", "name": "a__x", "function": { "name": "a__x" } });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["name"], json!("x"));
        assert_eq!(node["function"]["name"], json!("a__x"));
    }

    #[test]
    fn restore_function_member_when_outer_is_not_call_like() {
        let alias = alias_a_x();
        let mut node = json!({ "id": "call1", "function": { "name": "a__x" } });
        assert_eq!(restore_function_call_names(&mut node, &alias, 0), 1);
        assert_eq!(node["function"]["name"], json!("x"));
        assert_eq!(node["namespace"], json!("a"));
    }

    #[test]
    fn restore_is_noop_without_alias() {
        let mut node = json!({ "type": "function_call", "name": "a__x" });
        assert_eq!(
            restore_function_call_names(&mut node, &HashMap::new(), 0),
            0
        );
        assert_eq!(node["name"], json!("a__x"));
    }

    // -- patch_usage_deep ---------------------------------------------------------

    #[test]
    fn patch_usage_adds_default_reasoning_details() {
        let mut u = json!({ "input_tokens": 5, "output_tokens": 2 });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(0));
    }

    #[test]
    fn patch_usage_maps_legacy_token_details() {
        let mut u = json!({
            "prompt_tokens": 5,
            "completion_tokens": 2,
            "output_token_details": { "reasoning_tokens": 7 }
        });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(7));
    }

    #[test]
    fn patch_usage_keeps_existing_and_replaces_null_details() {
        let mut u = json!({
            "input_tokens": 5,
            "output_tokens": 2,
            "output_tokens_details": { "reasoning_tokens": 3 }
        });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(3));

        let mut u = json!({
            "input_tokens": 5,
            "output_tokens": 2,
            "output_token_details": { "reasoning_tokens": 4 },
            "output_tokens_details": null
        });
        patch_usage_deep(&mut u, 0);
        assert_eq!(u["output_tokens_details"]["reasoning_tokens"], json!(4));
    }

    #[test]
    fn patch_usage_skips_non_usage_objects() {
        let mut u = json!({ "input_tokens": 5, "foo": 1 });
        patch_usage_deep(&mut u, 0);
        assert!(u.get("output_tokens_details").is_none());
    }

    #[test]
    fn patch_usage_recurses_into_nested_objects() {
        let mut v = json!({ "response": { "usage": { "input_tokens": 1, "output_tokens": 1 } } });
        patch_usage_deep(&mut v, 0);
        assert_eq!(
            v["response"]["usage"]["output_tokens_details"]["reasoning_tokens"],
            json!(0)
        );
    }
}
