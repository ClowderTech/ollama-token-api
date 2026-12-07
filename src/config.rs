use std::env;

use regex::Regex;

#[derive(Debug, Clone)]
pub struct Config {
    pub ollama_url: String,
    pub upstream_api_key: String,
    pub testing: bool,
    pub responses_path_re: Regex,
    pub web_search_mode: String,
    pub fill_tool_strict: bool,
    pub compat_log: bool,
}

pub fn remove_trailing_slash(s: &str) -> String {
    s.strip_suffix('/').unwrap_or(s).to_string()
}

impl Config {
    pub fn from_env() -> Config {
        let ollama_url =
            remove_trailing_slash(&env::var("OLLAMA_URL").expect("OLLAMA_URL not set"));
        let upstream_api_key = env::var("UPSTREAM_API_KEY").unwrap_or_default();
        // TESTING=0/false/empty disables the bypass; any other value enables it.
        let testing = env::var("TESTING")
            .map(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(false);
        let responses_path_re = Regex::new(
            &env::var("RESPONSES_PATH_RE").unwrap_or_else(|_| "/v1/responses/?$".to_string()),
        )
        .unwrap();
        let web_search_mode = env::var("CODEX_WEB_SEARCH")
            .unwrap_or_else(|_| "stub".to_string())
            .to_lowercase();
        let fill_tool_strict =
            env::var("TOOL_STRICT").unwrap_or_else(|_| "fill".to_string()) != "leave";
        let compat_log = env::var("TOOL_COMPAT_LOG").unwrap_or_else(|_| "1".to_string()) != "0";

        Config {
            ollama_url,
            upstream_api_key,
            testing,
            responses_path_re,
            web_search_mode,
            fill_tool_strict,
            compat_log,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_trailing_slash_only_at_end() {
        assert_eq!(remove_trailing_slash("http://x/"), "http://x");
        assert_eq!(remove_trailing_slash("http://x"), "http://x");
        assert_eq!(remove_trailing_slash("http://x/y/"), "http://x/y");
    }

    #[test]
    fn default_responses_path_regex_shape() {
        let re = Regex::new("/v1/responses/?$").unwrap();
        assert!(re.is_match("/v1/responses"));
        assert!(re.is_match("/v1/responses/"));
        assert!(!re.is_match("/v1/chat/completions"));
        assert!(!re.is_match("/v1/responses/stream"));
    }
}
