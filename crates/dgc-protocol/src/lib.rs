//! Socket protocol shared by the dgc orchestrator daemon and its clients.
//!
//! This crate holds types only and performs no I/O. See
//! `docs/superpowers/specs/2026-11-25-orchestrator-design.md` §7.

pub mod event;
pub mod ids;
pub mod methods;
pub mod model;
pub mod review;
pub mod rpc;
pub mod run;

/// Repository-local environment variables reported by Git 2.56.1
/// 'git rev-parse --local-env-vars', including indexed configuration pairs.
pub fn is_git_repository_env(key: &[u8]) -> bool {
    matches!(
        key,
        b"GIT_ALTERNATE_OBJECT_DIRECTORIES"
            | b"GIT_CONFIG"
            | b"GIT_CONFIG_PARAMETERS"
            | b"GIT_CONFIG_COUNT"
            | b"GIT_OBJECT_DIRECTORY"
            | b"GIT_DIR"
            | b"GIT_WORK_TREE"
            | b"GIT_IMPLICIT_WORK_TREE"
            | b"GIT_GRAFT_FILE"
            | b"GIT_INDEX_FILE"
            | b"GIT_NO_REPLACE_OBJECTS"
            | b"GIT_REPLACE_REF_BASE"
            | b"GIT_PREFIX"
            | b"GIT_SHALLOW_FILE"
            | b"GIT_COMMON_DIR"
    ) || key.starts_with(b"GIT_CONFIG_KEY_")
        || key.starts_with(b"GIT_CONFIG_VALUE_")
}

/// Maximum stored agent ancestry supported by the daemon and MCP tools.
pub const MAX_AGENT_DEPTH: u32 = 8;

pub const MAX_TITLE_BYTES: usize = 256;
pub const MAX_AGENT_LABELS: usize = 32;
pub const MAX_LABEL_KEY_BYTES: usize = 64;
pub const MAX_LABEL_VALUE_BYTES: usize = 256;

/// Keep a title's prefix within the byte limit on a UTF-8 boundary.
pub fn truncate_title(title: &str) -> String {
    title[..title.floor_char_boundary(MAX_TITLE_BYTES)].to_owned()
}

/// Major version of the daemon socket protocol. Clients and daemon must agree.
pub const PROTOCOL_VERSION: u32 = 10;

pub const MAX_ANSWER_BYTES: usize = 4_096;
pub const MAX_DENY_MESSAGE_BYTES: usize = 16_384;
pub const MAX_PLAN_BODY_BYTES: usize = 65_536;

/// Return the displayable plan prefix and whether any bytes were dropped.
pub fn plan_body_prefix(body: &str) -> (&str, bool) {
    let end = body.floor_char_boundary(MAX_PLAN_BODY_BYTES);
    (&body[..end], end < body.len())
}

/// Unicode bidirectional formatting characters that can visually reorder text.
pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{200e}' | '\u{200f}' | '\u{061c}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Upper bound for one newline-delimited protocol message, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 1_048_576;

/// Serialized byte budget for an agent list result.
pub const AGENT_LIST_PAGE_BYTES: usize = 786_432;
pub const DEFAULT_AGENT_LIST_LIMIT: u32 = 500;
pub const MAX_AGENT_LIST_LIMIT: u32 = 1000;

/// Upper bound for human-readable summaries carried in events, in bytes.
pub const MAX_SUMMARY_BYTES: usize = 4096;

/// Upper bound for the serialized `raw` payload of a permission request, in bytes.
pub const MAX_PERMISSION_RAW_BYTES: usize = 65_536;

/// Upper bound for the text of one `assistant_text` / `user_message` event,
/// measured as JSON-escaped bytes, so that every event stays far below
/// [`MAX_MESSAGE_BYTES`]. Longer text is split into several events.
pub const MAX_EVENT_TEXT_BYTES: usize = 256 * 1024;

/// Split `text` into consecutive pieces whose JSON-escaped size is at most
/// [`MAX_EVENT_TEXT_BYTES`], on char boundaries. Empty text gives one empty
/// piece; concatenating the pieces gives `text` back.
pub fn chunk_text(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut size = 0;
    for (index, c) in text.char_indices() {
        let cost = json_escaped_len(c);
        if size + cost > MAX_EVENT_TEXT_BYTES && index > start {
            chunks.push(text[start..index].to_owned());
            start = index;
            size = 0;
        }
        size += cost;
    }
    if start < text.len() || chunks.is_empty() {
        chunks.push(text[start..].to_owned());
    }
    chunks
}

/// Bytes `c` takes inside a JSON string as serde_json writes it.
fn json_escaped_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if (c as u32) < 0x20 => 6,
        c => c.len_utf8(),
    }
}

/// Cut `text` to at most [`MAX_SUMMARY_BYTES`] bytes on a UTF-8 char
/// boundary. A cut text ends with `…(truncated, N bytes total)` (N is the
/// original length) and the result, marker included, stays within the limit.
pub fn truncate_summary(text: &str) -> String {
    if text.len() <= MAX_SUMMARY_BYTES {
        return text.to_owned();
    }
    let marker = format!("…(truncated, {} bytes total)", text.len());
    let mut end = MAX_SUMMARY_BYTES.saturating_sub(marker.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bytes `text` takes inside a JSON string.
    fn escaped_len(text: &str) -> usize {
        serde_json::to_string(text).expect("serialize").len() - 2
    }

    #[test]
    fn chunk_text_keeps_short_text_whole() {
        assert_eq!(chunk_text("hello"), vec!["hello".to_owned()]);
        assert_eq!(chunk_text(""), vec![String::new()]);
    }

    #[test]
    fn chunk_text_splits_long_text_on_char_boundaries() {
        let text = "aあ😀".repeat(100_000); // 800 KB
        let chunks = chunk_text(&text);
        assert!(chunks.len() >= 4, "{}", chunks.len());
        assert!(
            chunks
                .iter()
                .all(|c| escaped_len(c) <= MAX_EVENT_TEXT_BYTES)
        );
        assert!(chunks.iter().all(|c| !c.is_empty()));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn chunk_text_counts_json_escapes() {
        // Each control char escapes to six bytes (`\u0001`).
        let text = "\u{1}".repeat(MAX_EVENT_TEXT_BYTES);
        let chunks = chunk_text(&text);
        assert!(
            chunks
                .iter()
                .all(|c| escaped_len(c) <= MAX_EVENT_TEXT_BYTES)
        );
        assert_eq!(chunks.concat(), text);
        assert!(chunks.len() >= 6);
    }

    #[test]
    fn truncate_summary_keeps_short_text() {
        assert_eq!(truncate_summary("hello"), "hello");
    }

    #[test]
    fn truncate_summary_cuts_on_char_boundary_and_says_so() {
        // 3-byte chars: the cut must back off to a char boundary.
        let text = "あ".repeat(2000);
        let cut = truncate_summary(&text);
        assert!(cut.len() <= MAX_SUMMARY_BYTES, "{}", cut.len());
        let marker = "…(truncated, 6000 bytes total)";
        let kept = cut.strip_suffix(marker).expect("marker at the end");
        assert!(text.starts_with(kept));
        assert!(kept.len() > MAX_SUMMARY_BYTES - 64);
    }

    #[test]
    fn truncate_summary_marks_a_long_command() {
        let text = "x".repeat(10 * 1024);
        let cut = truncate_summary(&text);
        assert!(cut.len() <= MAX_SUMMARY_BYTES);
        assert!(cut.ends_with("…(truncated, 10240 bytes total)"), "{cut}");
        // Exactly at the limit nothing is cut.
        let exact = "y".repeat(MAX_SUMMARY_BYTES);
        assert_eq!(truncate_summary(&exact), exact);
    }
}

#[cfg(test)]
mod question_relay {
    use crate::methods::PermissionRespondParams;
    use crate::model::PendingPermission;
    use serde_json::json;

    #[test]
    fn protocol_10_roundtrips_question_relay() {
        assert_eq!(super::PROTOCOL_VERSION, 10);
        let response = json!({
            "id":"perm_00000000000000000000000000000001",
            "decision":"allow", "answers":[{"labels":["red"],"other":"magenta"}]
        });
        let decoded: PermissionRespondParams =
            serde_json::from_value(response.clone()).expect("decode response");
        assert_eq!(
            serde_json::to_value(decoded).expect("encode response"),
            response
        );

        let permission = json!({
            "id":"perm_00000000000000000000000000000001",
            "agent_id":"agt_00000000000000000000000000000001",
            "kind":"plan","summary":"ExitPlanMode","raw":{},"created_at":"2026-12-15T00:00:00Z",
            "body":"Create hello.txt","plan_file_path":"/WORKSPACE/plans/hello.md","body_truncated":true
        });
        let decoded: PendingPermission =
            serde_json::from_value(permission.clone()).expect("decode permission");
        assert_eq!(
            serde_json::to_value(decoded).expect("encode permission"),
            permission
        );
    }

    #[test]
    fn protocol_7_plan_prefix_keeps_utf8_boundaries() {
        let body = format!("{}\u{20ac}", "x".repeat(super::MAX_PLAN_BODY_BYTES - 1));
        let (prefix, truncated) = super::plan_body_prefix(&body);
        assert_eq!(prefix, &body[..super::MAX_PLAN_BODY_BYTES - 1]);
        assert!(truncated);
        let exact = "é".repeat(super::MAX_PLAN_BODY_BYTES / 2);
        assert_eq!(super::plan_body_prefix(&exact), (exact.as_str(), false));
    }

    #[test]
    fn protocol_7_omits_absent_permission_fields() {
        let response = json!({"id":"perm_00000000000000000000000000000001","decision":"deny"});
        let decoded: PermissionRespondParams =
            serde_json::from_value(response.clone()).expect("decode old response");
        assert_eq!(
            serde_json::to_value(decoded).expect("encode response"),
            response
        );
        let permission = json!({
            "id":"perm_00000000000000000000000000000001",
            "agent_id":"agt_00000000000000000000000000000001",
            "kind":"command","summary":"Bash","raw":{},"created_at":"2026-12-15T00:00:00Z"
        });
        let decoded: PendingPermission =
            serde_json::from_value(permission.clone()).expect("decode old permission");
        assert_eq!(
            serde_json::to_value(decoded).expect("encode permission"),
            permission
        );
    }
}
