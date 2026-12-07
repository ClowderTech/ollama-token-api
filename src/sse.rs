use std::collections::HashMap;

use serde_json::Value;

use crate::compat::{Alias, CompatLog, patch_usage_deep, restore_function_call_names};

pub fn transform_sse_line(
    line: &str,
    alias: &HashMap<String, Alias>,
    log: &mut CompatLog,
) -> Option<String> {
    let is_data = line.starts_with("data:") && !line.starts_with("data: [DONE]");
    if !is_data {
        return Some(format!("{}\n", line));
    }

    let payload = line
        .strip_prefix("data: ")
        .or_else(|| line.strip_prefix("data:"))
        .expect("is_data guarantees a data: prefix");

    match serde_json::from_str::<Value>(payload) {
        Ok(mut data) => {
            patch_usage_deep(&mut data, 0);
            log.restored += restore_function_call_names(&mut data, alias, 0);
            Some(format!("data: {}\n", serde_json::to_string(&data).unwrap()))
        }
        Err(_) => Some(format!("{}\n", line)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    #[test]
    fn sse_non_data_lines_pass_through() {
        let alias = HashMap::new();
        let mut log = CompatLog::default();
        assert_eq!(
            transform_sse_line("event: response.created", &alias, &mut log).as_deref(),
            Some("event: response.created\n")
        );
        assert_eq!(
            transform_sse_line("", &alias, &mut log).as_deref(),
            Some("\n")
        );
        assert_eq!(
            transform_sse_line("data: [DONE]", &alias, &mut log).as_deref(),
            Some("data: [DONE]\n")
        );
        assert_eq!(
            transform_sse_line("data: not-json", &alias, &mut log).as_deref(),
            Some("data: not-json\n")
        );
    }

    #[test]
    fn sse_data_line_is_patched_and_restored() {
        let alias = alias_a_x();
        let mut log = CompatLog::default();
        let line = "data: {\"type\":\"response.output_item.added\",\
                    \"item\":{\"type\":\"function_call\",\"name\":\"a__x\"},\
                    \"usage\":{\"input_tokens\":1,\"output_tokens\":1}}";
        let out = transform_sse_line(line, &alias, &mut log).unwrap();
        assert!(out.starts_with("data: "));
        let parsed: Value = serde_json::from_str(&out[6..]).unwrap();
        assert_eq!(parsed["item"]["name"], json!("x"));
        assert_eq!(parsed["item"]["namespace"], json!("a"));
        assert_eq!(
            parsed["usage"]["output_tokens_details"]["reasoning_tokens"],
            json!(0)
        );
        assert_eq!(log.restored, 1);
    }

    #[test]
    fn sse_data_without_space_after_colon_is_parsed() {
        let mut log = CompatLog::default();
        let out = transform_sse_line(
            "data:{\"input_tokens\":1,\"output_tokens\":1}",
            &HashMap::new(),
            &mut log,
        )
        .unwrap();
        let parsed: Value = serde_json::from_str(&out[6..]).unwrap();
        assert_eq!(
            parsed["output_tokens_details"]["reasoning_tokens"],
            json!(0)
        );
    }
}
