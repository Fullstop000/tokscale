//! GitHub Copilot CLI session parser
//!
//! Parses JSONL files from ~/.copilot/session-state/<uuid>/events.jsonl

use super::utils::{file_modified_timestamp_ms, parse_timestamp_str};
use super::UnifiedMessage;
use crate::TokenBreakdown;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone)]
pub(crate) struct CopilotParseState {
    pub current_model: Option<String>,
    pub workspace_key: Option<String>,
    pub workspace_label: Option<String>,
}

impl Default for CopilotParseState {
    fn default() -> Self {
        Self {
            current_model: None,
            workspace_key: None,
            workspace_label: None,
        }
    }
}

/// Parse a Copilot events.jsonl file.
pub fn parse_copilot_file(path: &Path) -> Vec<UnifiedMessage> {
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let fallback_timestamp = file_modified_timestamp_ms(path);
    let session_id = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let workspace_key = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|_| {
            let yaml_path = path.parent()?.join("workspace.yaml");
            if yaml_path.exists() {
                if let Ok(content) = std::fs::read_to_string(&yaml_path) {
                    for line in content.lines() {
                        if line.starts_with("cwd:") {
                            return Some(line[4..].trim().to_string());
                        }
                    }
                }
            }
            None
        });

    let workspace_label = workspace_key.as_ref().and_then(|key| {
        key.rsplit('/')
            .find(|s| !s.is_empty())
            .map(|s| s.to_string())
    });

    let mut state = CopilotParseState {
        workspace_key,
        workspace_label,
        current_model: None,
    };

    let reader = BufReader::new(file);
    parse_copilot_reader(reader, &session_id, fallback_timestamp, &mut state)
}

fn get_string_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(|v| v.as_str().map(|s| s.to_string()))
}

fn get_i64_field(value: &serde_json::Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| v.as_i64())
}

fn parse_copilot_reader<R: BufRead>(
    mut reader: R,
    session_id: &str,
    fallback_timestamp: i64,
    state: &mut CopilotParseState,
) -> Vec<UnifiedMessage> {
    let mut messages = Vec::with_capacity(64);
    let mut line = String::with_capacity(4096);

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };

        let event_type = value.get("type").and_then(|v| v.as_str()).unwrap_or("");

        match event_type {
            "session.start" => {
                if let Some(context) = value.get("data").and_then(|d| d.get("context")) {
                    if let Some(cwd) = context.get("cwd").and_then(|v| v.as_str()) {
                        state.workspace_key = Some(cwd.to_string());
                        state.workspace_label = cwd
                            .rsplit('/')
                            .find(|s| !s.is_empty())
                            .map(|s| s.to_string());
                    }
                }
                if state.current_model.is_none() {
                    state.current_model = Some("claude-sonnet-4".to_string());
                }
            }
            "assistant.message" => {
                let data = match value.get("data") {
                    Some(d) => d,
                    None => continue,
                };

                let raw_output_tokens = get_i64_field(data, "outputTokens");
                let output_tokens = match raw_output_tokens {
                    Some(t) => t.max(0),
                    None => continue,
                };
                // Skip if output tokens is 0 and was originally 0 (not clamped from negative)
                if output_tokens == 0 && raw_output_tokens == Some(0) {
                    continue;
                }

                let timestamp = value
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .and_then(|ts| parse_timestamp_str(ts))
                    .unwrap_or(fallback_timestamp);

                let model = state.current_model.clone().unwrap_or_else(|| "unknown".to_string());

                let mut unified = UnifiedMessage::new(
                    "copilot",
                    model,
                    "github-copilot",
                    session_id.to_string(),
                    timestamp,
                    TokenBreakdown {
                        input: 0, // Copilot CLI doesn't expose input tokens
                        output: output_tokens,
                        cache_read: 0,
                        cache_write: 0,
                        reasoning: 0,
                    },
                    0.0,
                );

                unified.workspace_key = state.workspace_key.clone();
                unified.workspace_label = state.workspace_label.clone();

                messages.push(unified);
            }
            "tool.execution_complete" => {
                if let Some(data) = value.get("data") {
                    if let Some(model) = get_string_field(data, "model") {
                        if !model.is_empty() {
                            state.current_model = Some(model);
                        }
                    }
                }
            }
            "session.model_change" => {
                if let Some(data) = value.get("data") {
                    if let Some(new_model) = get_string_field(data, "newModel") {
                        if !new_model.is_empty() {
                            state.current_model = Some(new_model);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_test_file(content: &str) -> Cursor<Vec<u8>> {
        Cursor::new(content.as_bytes().to_vec())
    }

    #[test]
    fn test_parse_session_start_and_assistant_message() {
        let content = r#"{"type":"session.start","data":{"sessionId":"test-uuid","version":1,"producer":"copilot-agent","copilotVersion":"1.0.20","startTime":"2026-04-07T16:25:48.039Z","context":{"cwd":"/Users/test/repo","gitRoot":"/Users/test/repo","branch":"main","repository":"test/repo","hostType":"github"}},"id":"abc","timestamp":"2026-04-07T16:25:48.058Z","parentId":null}
{"type":"assistant.message","data":{"messageId":"msg-1","content":"Hello","outputTokens":150},"id":"def","timestamp":"2026-04-07T16:26:22.705Z","parentId":"parent"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "test-uuid", 0, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].client, "copilot");
        assert_eq!(msgs[0].tokens.output, 150);
        assert_eq!(msgs[0].provider_id, "github-copilot");
    }

    #[test]
    fn test_parse_multiple_assistant_messages() {
        let content = r#"{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":100},"timestamp":"2026-04-07T16:26:00Z"}
{"type":"assistant.message","data":{"messageId":"msg-2","outputTokens":200},"timestamp":"2026-04-07T16:27:00Z"}
{"type":"assistant.message","data":{"messageId":"msg-3","outputTokens":300},"timestamp":"2026-04-07T16:28:00Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].tokens.output, 100);
        assert_eq!(msgs[1].tokens.output, 200);
        assert_eq!(msgs[2].tokens.output, 300);
    }

    #[test]
    fn test_model_tracked_from_tool_execution() {
        let content = r#"{"type":"tool.execution_complete","data":{"toolCallId":"tool-1","model":"claude-sonnet-4.6","success":true},"timestamp":"2026-04-07T16:26:00Z"}
{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":250},"timestamp":"2026-04-07T16:26:01Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].model_id, "claude-sonnet-4.6");
    }

    #[test]
    fn test_model_tracked_from_session_model_change() {
        let content = r#"{"type":"session.model_change","data":{"previousModel":"claude-sonnet-4","newModel":"claude-opus-4"},"timestamp":"2026-04-07T16:26:00Z"}
{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":180},"timestamp":"2026-04-07T16:26:01Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].model_id, "claude-opus-4");
    }

    #[test]
    fn test_zero_output_tokens_skipped() {
        let content = r#"{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":0},"timestamp":"2026-04-07T16:26:00Z"}
{"type":"assistant.message","data":{"messageId":"msg-2","outputTokens":100},"timestamp":"2026-04-07T16:27:00Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].tokens.output, 100);
    }

    #[test]
    fn test_negative_output_tokens_clamped_to_zero() {
        let content = r#"{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":-50},"timestamp":"2026-04-07T16:26:00Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].tokens.output, 0);
    }

    #[test]
    fn test_unknown_model_when_not_set() {
        let content = r#"{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":100},"timestamp":"2026-04-07T16:26:00Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].model_id, "unknown");
    }

    #[test]
    fn test_fallback_timestamp_used_when_missing() {
        let content = r#"{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":100}}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 1700000000000, &mut state);

        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].timestamp, 1700000000000);
    }

    #[test]
    fn test_ignores_other_event_types() {
        let content = r#"{"type":"session.mode_changed","data":{"previousMode":"interactive","newMode":"plan"},"timestamp":"2026-04-07T16:26:00Z"}
{"type":"assistant.turn_start","data":{"turnId":"0"},"timestamp":"2026-04-07T16:26:01Z"}
{"type":"assistant.turn_end","data":{"turnId":"0"},"timestamp":"2026-04-07T16:26:02Z"}
{"type":"assistant.message","data":{"messageId":"msg-1","outputTokens":100},"timestamp":"2026-04-07T16:26:03Z"}
"#;
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn test_empty_file_returns_empty() {
        let content = "";
        let cursor = make_test_file(content);
        let mut state = CopilotParseState::default();
        let msgs = parse_copilot_reader(cursor, "session-1", 0, &mut state);

        assert!(msgs.is_empty());
    }
}
