//! Conservative Pi session JSONL ingestion.
//!
//! Pi stores sessions below `~/.pi/agent/sessions/`. Records mix user-visible
//! messages with thinking blocks, model/config metadata, tool calls, and tool
//! output. This parser keeps durable user/assistant text and bounded, visibly
//! non-sensitive tool I/O; it never emits thinking or encrypted/private data.

use std::path::Path;

use serde_json::Value;

use super::chunker::Chunk;

const MAX_TOOL_TEXT_LEN: usize = 10_000;

/// Parse Pi session JSONL into dense semantic chunks.
pub fn chunk_pi_jsonl(content: &str) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    for (line_index, line) in content.lines().enumerate() {
        let Ok(entry) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let Some(text) = extract_message(&entry) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let line_number = (line_index + 1) as i32;
        chunks.push(Chunk {
            chunk_index: chunks.len() as i32,
            content: text,
            start_line: line_number,
            end_line: line_number,
        });
    }
    chunks
}

fn extract_message(entry: &Value) -> Option<String> {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    let message = entry.get("message")?;
    let role = message.get("role")?.as_str()?;
    let blocks = message.get("content")?.as_array()?;
    let mut parts = Vec::new();

    match role {
        "user" | "assistant" => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !looks_sensitive_text(text)
                        {
                            parts.push(text.to_string());
                        }
                    }
                    Some("toolCall") if role == "assistant" => {
                        let arguments = block.get("arguments").unwrap_or(&Value::Null);
                        if has_sensitive_key(arguments) {
                            continue;
                        }
                        let rendered = serde_json::to_string(arguments).unwrap_or_default();
                        if rendered.is_empty() || rendered.len() > MAX_TOOL_TEXT_LEN {
                            continue;
                        }
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        parts.push(format!("[tool_call:{name}] {rendered}"));
                    }
                    // Explicitly omit `thinking`, `thinkingSignature`, images,
                    // and unknown extension-defined blocks.
                    _ => {}
                }
            }
        }
        "toolResult" => {
            if has_sensitive_key(message) {
                return None;
            }
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if !text.is_empty()
                    && text.len() <= MAX_TOOL_TEXT_LEN
                    && !looks_sensitive_text(text)
                {
                    parts.push(text.to_string());
                }
            }
        }
        _ => return None,
    }

    if parts.is_empty() {
        None
    } else {
        let label = if role == "toolResult" {
            "tool_output"
        } else {
            role
        };
        Some(format!("[{label}] {}", parts.join("\n")))
    }
}

fn has_sensitive_key(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, nested)| {
            let key = key.to_ascii_lowercase();
            [
                "api_key",
                "apikey",
                "authorization",
                "cookie",
                "credential",
                "encrypted",
                "password",
                "private_key",
                "secret",
                "token",
            ]
            .iter()
            .any(|needle| key.contains(needle))
                || has_sensitive_key(nested)
        }),
        Value::Array(values) => values.iter().any(has_sensitive_key),
        _ => false,
    }
}

/// Fail closed on common credential representations embedded in otherwise
/// ordinary text blocks. The patterns intentionally require an assignment,
/// authorization header, private-key marker, or token-shaped prefix so a user
/// can discuss credentials without having the entire message discarded.
fn looks_sensitive_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("authorization: bearer ")
        || lower.contains("-----begin private key-----")
        || lower.contains("-----begin rsa private key-----")
        || lower.contains("-----begin openssh private key-----")
        || [
            "api_key=",
            "apikey=",
            "password=",
            "secret=",
            "token=",
            "\"api_key\":",
            "\"password\":",
            "\"secret\":",
            "\"token\":",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
        || text
            .split(|character: char| character.is_whitespace() || character == '"')
            .any(|word| (word.starts_with("sk-") || word.starts_with("ghp_")) && word.len() >= 20)
}

/// True only for Pi agent session transcripts, never arbitrary JSONL.
pub fn is_pi_session_jsonl(path: &Path) -> bool {
    let path = path.to_string_lossy();
    path.contains("/.pi/agent/sessions/") && path.ends_with(".jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn retains_user_assistant_and_bounded_tool_io() {
        let input = concat!(
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"plan this"}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"private chain"},{"type":"text","text":"Here is the plan"},{"type":"toolCall","name":"read","arguments":{"path":"src/lib.rs"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"toolResult","content":[{"type":"text","text":"pub mod scheduler;"}]}}"#,
        );
        let chunks = chunk_pi_jsonl(input);
        assert_eq!(chunks.len(), 3);
        assert!(chunks[0].content.contains("plan this"));
        assert!(chunks[1].content.contains("Here is the plan"));
        assert!(chunks[1].content.contains("tool_call:read"));
        assert!(!chunks[1].content.contains("private chain"));
        assert!(chunks[2].content.contains("pub mod scheduler"));
    }

    #[test]
    fn excludes_metadata_private_payloads_and_oversized_output() {
        let oversized = "x".repeat(MAX_TOOL_TEXT_LEN + 1);
        let records = [
            json!({"type":"session", "cwd":"/tmp"}),
            json!({"type":"thinking_level_change", "thinkingLevel":"high"}),
            json!({"type":"message", "message":{"role":"assistant", "content":[{"type":"thinking", "thinking":"hidden"}]}}),
            json!({"type":"message", "message":{"role":"assistant", "content":[{"type":"toolCall", "name":"login", "arguments":{"api_key":"secret"}}]}}),
            json!({"type":"message", "message":{"role":"toolResult", "token":"secret", "content":[{"type":"text", "text":"leak"}]}}),
            json!({"type":"message", "message":{"role":"toolResult", "content":[{"type":"text", "text":oversized}]}}),
        ];
        let input = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(chunk_pi_jsonl(&input).is_empty());
    }

    #[test]
    fn excludes_credentials_embedded_in_visible_text() {
        let records = [
            json!({"type":"message", "message":{"role":"user", "content":[{"type":"text", "text":"Authorization: Bearer actual-secret"}]}}),
            json!({"type":"message", "message":{"role":"assistant", "content":[{"type":"text", "text":"api_key=actual-secret"}]}}),
            json!({"type":"message", "message":{"role":"toolResult", "content":[{"type":"text", "text":"-----BEGIN PRIVATE KEY-----"}]}}),
        ];
        let input = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(chunk_pi_jsonl(&input).is_empty());

        let safe = json!({"type":"message", "message":{"role":"user", "content":[{"type":"text", "text":"Explain how API keys should be stored"}]}});
        assert_eq!(chunk_pi_jsonl(&safe.to_string()).len(), 1);
    }

    #[test]
    fn indices_are_dense_and_source_lines_survive_malformed_records() {
        let input = concat!(
            "not json\n",
            r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"first"}]}}"#,
            "\n\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"second"}]}}"#,
        );
        let chunks = chunk_pi_jsonl(input);
        assert_eq!(chunks.len(), 2);
        assert_eq!((chunks[0].chunk_index, chunks[0].start_line), (0, 2));
        assert_eq!((chunks[1].chunk_index, chunks[1].start_line), (1, 4));
    }

    #[test]
    fn detects_only_pi_session_paths() {
        assert!(is_pi_session_jsonl(Path::new(
            "/home/user/.pi/agent/sessions/project/session.jsonl"
        )));
        assert!(!is_pi_session_jsonl(Path::new(
            "/home/user/.pi/agent/auth.json"
        )));
        assert!(!is_pi_session_jsonl(Path::new("/project/data.jsonl")));
    }

    proptest! {
        #[test]
        fn sensitive_tool_arguments_are_never_emitted(secret in ".{0,256}") {
            let record = json!({
                "type":"message",
                "message":{
                    "role":"assistant",
                    "content":[{
                        "type":"toolCall",
                        "name":"login",
                        "arguments":{"authorization_token": secret}
                    }]
                }
            });
            prop_assert!(chunk_pi_jsonl(&record.to_string()).is_empty());
        }

        #[test]
        fn arbitrary_non_json_text_is_ignored(input in "[a-zA-Z ]{0,512}") {
            prop_assert!(chunk_pi_jsonl(&input).is_empty());
        }
    }
}
