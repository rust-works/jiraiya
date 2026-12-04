//! Large-output handling for MCP tool responses.
//!
//! MCP clients have to render whatever a tool returns into a chat transcript.
//! Responses in the megabytes can blow out context windows and make the
//! transcript unreadable. We cap responses at a default limit and report that
//! truncation happened so the client/assistant can react (e.g., narrow the
//! range, request pagination).

use std::ops::Range;

use rmcp::model::{CallToolResult, ContentBlock as Content};
use serde_json::json;

/// Default maximum response size in bytes (100 KB).
///
/// Chosen as a practical balance: large enough to hold most commit-range
/// analyses, JIRA issue bodies, or Confluence page content, small enough to
/// stay well under common client context limits.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 100 * 1024;

/// Truncation marker appended to responses that exceed the limit.
const TRUNCATION_MARKER: &str = "\n\n[output truncated]";

/// Truncates `text` to at most `limit` bytes, preserving a UTF-8 boundary.
///
/// Returns the (possibly truncated) text and a flag indicating whether
/// truncation happened. When truncated, a small marker is appended so callers
/// reading the raw text still see a clear signal; programmatic callers should
/// rely on the boolean flag instead.
///
/// A `limit` of 0 is treated as "no limit" because it is almost always a
/// configuration mistake rather than an explicit request to drop everything.
pub fn truncate_response(text: String, limit: usize) -> (String, bool) {
    if limit == 0 || text.len() <= limit {
        return (text, false);
    }

    // `floor_char_boundary` is nightly-only, so walk backwards from `limit`
    // until we land on a valid char boundary.
    let mut cutoff = limit;
    while cutoff > 0 && !text.is_char_boundary(cutoff) {
        cutoff -= 1;
    }

    let mut truncated = text;
    truncated.truncate(cutoff);
    truncated.push_str(TRUNCATION_MARKER);
    (truncated, true)
}

/// Wraps a text result in a `CallToolResult`, applying the configured response
/// cap and emitting a second `Content::text` payload carrying a JSON
/// `{"truncated": bool, "original_bytes": usize}` marker when truncation
/// happened.
///
/// Shared by every tool that can produce large output so the truncation
/// contract is consistent across the MCP surface. The cap is
/// `settings.mcp.max_response_bytes` when set, else
/// [`DEFAULT_MAX_RESPONSE_BYTES`] (issue #620). The answer of a call that
/// wrote to the site goes through [`build_record_result`] instead, which
/// keeps the record of what was written.
pub(crate) fn build_truncated_result(text: String) -> CallToolResult {
    build_record_result(text, 0..0)
}

/// Wraps the answer of a call that wrote to the site. The bytes of `text` in
/// `record` say what was written (a new ID, a task ID) and are returned whole,
/// even when they alone exceed the cap: a caller that lost them could not tell
/// what happened, and might write again. The cap cuts only the text before and
/// after them, as [`build_truncated_result`] does.
///
/// Keep the record short: it is the one part of an answer the cap does not
/// bound.
///
/// # Panics
///
/// When `record` is not a range of whole characters of `text`.
pub(crate) fn build_record_result(text: String, record: Range<usize>) -> CallToolResult {
    build_record_result_with(text, record, response_cap())
}

/// The cap on a tool answer, in bytes.
fn response_cap() -> usize {
    #[cfg(test)]
    if let Some(cap) = capping::overridden() {
        return cap;
    }
    crate::utils::settings::Settings::load_mcp()
        .max_response_bytes
        .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES)
}

/// Wraps the short confirmation of a write, such as `status: ok` or what a
/// removal removed: all of it is the record (see [`build_record_result`]).
/// Not for an answer whose size depends on how much a call selected.
pub(crate) fn confirmation_result(text: String) -> CallToolResult {
    let end = text.len();
    build_record_result(text, 0..end)
}

/// Wraps a document that the caller may edit and write back — the output of
/// `jira_read`, `confluence_read` and `atlassian_convert` — in a
/// `CallToolResult` without the response cap: a document cut short would, once
/// written back, delete the rest of the issue or page. The `*_to_file` sibling
/// of each read tool (`jira_read_to_file`, `confluence_read_to_file`) keeps a
/// large one out of the caller's context instead.
pub(crate) fn whole_document_result(text: String) -> CallToolResult {
    CallToolResult::success(vec![Content::text(text)])
}

/// Cap-parameterised core of [`build_record_result`], split out so the
/// truncation contract can be unit-tested against an explicit `limit` without
/// reading `settings.json` from the caller's real home directory.
fn build_record_result_with(text: String, record: Range<usize>, limit: usize) -> CallToolResult {
    let original_bytes = text.len();
    if limit == 0 || original_bytes <= limit {
        return CallToolResult::success(vec![Content::text(text)]);
    }
    let (before, rest) = text.split_at(record.start);
    let (record, after) = rest.split_at(record.len());
    // What the record leaves of the cap goes to the text before it, and what
    // that leaves to the text after.
    let room = limit.saturating_sub(record.len());
    let cut_before = cut(before, room);
    let cut_after = cut(after, room.saturating_sub(before.len()));
    let truncated = cut_before.is_some() || cut_after.is_some();
    let mut body = match cut_before {
        // The record starts on a line of its own.
        Some(cut) => cut + "\n",
        None => before.to_string(),
    };
    body.push_str(record);
    body.push_str(&cut_after.unwrap_or_else(|| after.to_string()));
    let mut content = vec![Content::text(body)];
    if truncated {
        let marker = json!({
            "truncated": true,
            "original_bytes": original_bytes,
            "limit_bytes": limit,
        });
        content.push(Content::text(marker.to_string()));
    }
    CallToolResult::success(content)
}

/// `text` cut to `room` bytes on a character boundary, with the truncation
/// marker, or `None` when it fits. Unlike [`truncate_response`], no room is no
/// room rather than no limit.
fn cut(text: &str, room: usize) -> Option<String> {
    if text.len() <= room {
        return None;
    }
    if room == 0 {
        return Some(TRUNCATION_MARKER.to_string());
    }
    Some(truncate_response(text.to_string(), room).0)
}

/// Helpers for tests of tool answers under a response cap.
#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod capping {
    use std::cell::Cell;

    use rmcp::model::CallToolResult;

    thread_local! {
        static CAP: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// The cap [`cap_responses_at`] set on this thread, if its guard is live.
    pub(super) fn overridden() -> Option<usize> {
        CAP.get()
    }

    /// Restores the configured cap when dropped.
    pub(crate) struct CapGuard;

    impl Drop for CapGuard {
        fn drop(&mut self) {
            CAP.set(None);
        }
    }

    /// Caps the answers built on this thread at `bytes` while the guard lives,
    /// in place of `settings.json`: a small cap written to the settings of the
    /// shared `HOME` would cut the answers of tests running beside this one.
    /// For a test on a current-thread runtime, `tokio::test`'s default.
    pub(crate) fn cap_responses_at(bytes: usize) -> CapGuard {
        CAP.set(Some(bytes));
        CapGuard
    }

    /// The text of each content block of `result`.
    pub(crate) fn texts(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .map(|block| block.as_text().unwrap().text.clone())
            .collect()
    }

    /// The text of `result`'s answer, which must say it was cut.
    pub(crate) fn cut_answer(result: &CallToolResult) -> String {
        let mut texts = texts(result);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts[1].contains(r#""truncated":true"#), "{texts:?}");
        texts.swap_remove(0)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::capping::texts;
    use super::*;
    use crate::utils::secret_env::tests::{production_sources, Source};

    /// Where `code`, the production source of a file of `src/mcp`, may answer
    /// a tool call without the response cap: it builds a result itself, or a
    /// handler returns something other than a built result, which `rmcp`
    /// would wrap uncapped.
    fn uncapped_answers(code: &str) -> Vec<String> {
        let mut found = Vec::new();
        let constructor = ["CallToolResult", "::"].concat();
        for (at, _) in code.match_indices(&constructor) {
            let rest = &code[at + constructor.len()..];
            if !rest.starts_with("error(") {
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                found.push(format!("builds a result with `{constructor}{name}`"));
            }
        }
        let mut lines = code.lines();
        while let Some(line) = lines.next() {
            let line = line.trim();
            if !line.starts_with("#[tool(") && line != "#[tool]" {
                continue;
            }
            // The signature runs from the `fn` line after the attribute to the
            // brace that opens the body.
            let signature: String = lines
                .by_ref()
                .skip_while(|line| {
                    let line = line.trim_start();
                    ![
                        "fn ",
                        "async fn ",
                        "pub fn ",
                        "pub async fn ",
                        "pub(crate) ",
                    ]
                    .iter()
                    .any(|start| line.starts_with(start))
                })
                .scan(false, |open, line| {
                    if *open {
                        return None;
                    }
                    *open = line.trim_end().ends_with('{');
                    Some(line.trim())
                })
                .collect::<Vec<_>>()
                .join(" ");
            if !signature.contains("-> Result<CallToolResult, McpError>") {
                found.push(format!(
                    "has a tool that returns no built result: `{signature}`"
                ));
            }
        }
        found
    }

    /// The production sources of `src/mcp`.
    fn mcp_sources() -> Vec<Source> {
        let sources: Vec<Source> = production_sources()
            .into_iter()
            .filter(|source| source.rel.starts_with("mcp/"))
            .collect();
        assert!(
            sources.iter().any(|s| s.rel == "mcp/jira_bulk_tools.rs"),
            "the scan of src/mcp finds nothing"
        );
        sources
    }

    /// Issues #88 and #568: tool answers bypassed `max_response_bytes`. Every
    /// answer is built here, by [`build_truncated_result`], by
    /// [`build_record_result`] or [`confirmation_result`] for the record of a
    /// write, or by [`whole_document_result`] for a document the caller may
    /// write back.
    #[test]
    fn every_tool_answer_is_capped() {
        for source in mcp_sources() {
            if source.rel == "mcp/truncate.rs" {
                continue;
            }
            let found = uncapped_answers(&source.code);
            assert!(
                found.is_empty(),
                "{} may answer without the response cap; build the answer with a function of \
                 mcp/truncate.rs: {found:?}",
                source.rel
            );
        }
    }

    /// Only a document the caller may write back is returned whole, so a new
    /// call of [`whole_document_result`] is looked at here.
    #[test]
    fn only_documents_are_returned_whole() {
        let call = ["whole_document", "_result("].concat();
        let mut calls: Vec<(String, usize)> = mcp_sources()
            .into_iter()
            .filter(|source| source.rel != "mcp/truncate.rs")
            .map(|source| (source.rel, source.code.matches(&call).count()))
            .filter(|(_, count)| *count > 0)
            .collect();
        calls.sort();
        let expected = [
            ("mcp/atlassian_tools.rs", 1),
            ("mcp/confluence_template_tools.rs", 1),
            ("mcp/confluence_tools.rs", 1),
            ("mcp/jira_core_tools.rs", 2),
        ]
        .map(|(file, count)| (file.to_string(), count));
        assert_eq!(calls, expected);
    }

    #[test]
    fn the_guard_flags_an_uncapped_answer() {
        let capped = "#[tool(\n    description = \"x\"\n)]\npub async fn a(\n    &self,\n) -> \
                      Result<CallToolResult, McpError> {\n    Ok(build_truncated_result(text))\n}\n\
                      fn b() { CallToolResult::error(vec![]); }\n";
        assert_eq!(uncapped_answers(capped), Vec::<String>::new());

        for constructor in ["success(vec![])", "structured(value)", "default()"] {
            let code = ["fn a() { CallToolResult", "::", constructor, "; }"].concat();
            assert_eq!(uncapped_answers(&code).len(), 1, "{code}");
        }
        for returns in ["String", "Result<String, McpError>", "Json<Answer>"] {
            let code =
                format!("#[tool(description = \"x\")]\nasync fn a(&self) -> {returns} {{\n}}\n");
            assert_eq!(uncapped_answers(&code).len(), 1, "{code}");
        }
    }

    #[test]
    fn short_text_is_unchanged() {
        let (out, truncated) = truncate_response("hello".to_string(), 100);
        assert_eq!(out, "hello");
        assert!(!truncated);
    }

    #[test]
    fn exact_length_is_unchanged() {
        let (out, truncated) = truncate_response("hello".to_string(), 5);
        assert_eq!(out, "hello");
        assert!(!truncated);
    }

    #[test]
    fn over_limit_is_truncated_with_marker() {
        let input = "a".repeat(1000);
        let (out, truncated) = truncate_response(input, 100);
        assert!(truncated);
        assert!(out.len() < 1000);
        assert!(out.starts_with(&"a".repeat(100)));
        assert!(out.contains("[output truncated]"));
    }

    #[test]
    fn zero_limit_means_no_limit() {
        let input = "abc".repeat(1000);
        let original_len = input.len();
        let (out, truncated) = truncate_response(input, 0);
        assert!(!truncated);
        assert_eq!(out.len(), original_len);
    }

    #[test]
    fn utf8_boundary_preserved() {
        // Four-byte emoji; cutting in the middle would produce invalid UTF-8.
        // The input is a sequence of 🦀 (4 bytes each); cap mid-codepoint.
        let input: String = "🦀".repeat(50);
        let (out, truncated) = truncate_response(input, 10); // mid-codepoint
        assert!(truncated);
        // Must be valid UTF-8 — `String` enforces this, but the content
        // before the marker must also align to a char boundary so no partial
        // emoji are present.
        let body = out.trim_end_matches("[output truncated]");
        // Every character in the body is the crab emoji.
        for ch in body.chars() {
            assert!(ch == '🦀' || ch == '\n');
        }
    }

    #[test]
    fn default_cap_is_100kb() {
        assert_eq!(DEFAULT_MAX_RESPONSE_BYTES, 102_400);
    }

    #[test]
    fn empty_string_is_not_truncated() {
        let (out, truncated) = truncate_response(String::new(), 100);
        assert_eq!(out, "");
        assert!(!truncated);
    }

    #[test]
    fn build_truncated_result_leaves_small_output_alone() {
        let result = build_truncated_result("hello".to_string());
        assert_eq!(result.content.len(), 1);
    }

    #[test]
    fn build_truncated_result_appends_marker_when_over_cap() {
        // Use the cap-parameterised core so the assertion is independent of any
        // `settings.json` in the test runner's real home directory.
        let big = "x".repeat(DEFAULT_MAX_RESPONSE_BYTES + 1024);
        let result = build_record_result_with(big, 0..0, DEFAULT_MAX_RESPONSE_BYTES);
        assert_eq!(result.content.len(), 2, "expected body + truncation marker");
        let marker_raw = result.content[1]
            .as_text()
            .expect("second payload should be text")
            .text
            .clone();
        let parsed: serde_json::Value = serde_json::from_str(&marker_raw).expect("marker is JSON");
        assert_eq!(parsed["truncated"], serde_json::Value::Bool(true));
        let original = parsed["original_bytes"].as_u64().unwrap();
        let limit = parsed["limit_bytes"].as_u64().unwrap();
        assert!(original > limit);
        assert_eq!(limit, DEFAULT_MAX_RESPONSE_BYTES as u64);
    }

    #[test]
    fn build_truncated_result_with_honours_custom_cap() {
        // A settings-provided `max_response_bytes` (issue #620) truncates at the
        // configured limit and reports it in the marker.
        let custom_limit = 32usize;
        let result = build_record_result_with("y".repeat(1024), 0..0, custom_limit);
        assert_eq!(result.content.len(), 2, "expected body + truncation marker");
        let marker_raw = result.content[1]
            .as_text()
            .expect("second payload should be text")
            .text
            .clone();
        let parsed: serde_json::Value = serde_json::from_str(&marker_raw).expect("marker is JSON");
        assert_eq!(parsed["limit_bytes"].as_u64().unwrap(), custom_limit as u64);
        assert_eq!(parsed["original_bytes"].as_u64().unwrap(), 1024);
    }

    #[test]
    fn build_truncated_result_with_zero_cap_disables_truncation() {
        // `0` means "no limit" (matching `truncate_response`), so a large body
        // passes through untouched with no marker.
        let result = build_record_result_with("z".repeat(DEFAULT_MAX_RESPONSE_BYTES + 1), 0..0, 0);
        assert_eq!(result.content.len(), 1, "no truncation marker expected");
    }

    /// Caps `before` + `record` + `after` at `limit` around `record`.
    fn capped(before: &str, record: &str, after: &str, limit: usize) -> Vec<String> {
        let text = format!("{before}{record}{after}");
        let range = before.len()..before.len() + record.len();
        texts(&build_record_result_with(text, range, limit))
    }

    #[test]
    fn a_record_that_fits_the_cap_leaves_the_answer_alone() {
        assert_eq!(
            capped("warning\n", "id", "\ndetail", 64),
            ["warning\nid\ndetail"]
        );
        assert_eq!(
            capped(&"w".repeat(64), "id", &"d".repeat(64), 0),
            [format!("{}id{}", "w".repeat(64), "d".repeat(64))]
        );
    }

    #[test]
    fn the_text_before_a_record_is_cut_to_keep_it() {
        let answer = capped(&"w".repeat(100), "Updated 777", "", 30);
        assert_eq!(
            answer[0],
            format!("{}{TRUNCATION_MARKER}\nUpdated 777", "w".repeat(19))
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&answer[1]).unwrap(),
            json!({"truncated": true, "original_bytes": 111, "limit_bytes": 30})
        );
    }

    #[test]
    fn the_text_after_a_record_is_cut_to_keep_it() {
        let answer = capped("", "task_id: '77'\n", &"d".repeat(100), 30);
        assert_eq!(
            answer[0],
            format!("task_id: '77'\n{}{TRUNCATION_MARKER}", "d".repeat(16))
        );
        assert_eq!(answer.len(), 2);
    }

    #[test]
    fn a_record_larger_than_the_cap_is_still_whole() {
        let answer = capped("warning\n", "Updated 777", "\ndetail", 3);
        assert_eq!(
            answer[0],
            format!("{TRUNCATION_MARKER}\nUpdated 777{TRUNCATION_MARKER}")
        );
        assert_eq!(answer.len(), 2);
    }

    #[test]
    fn an_answer_that_is_all_record_does_not_say_it_was_cut() {
        assert_eq!(capped("", "status: ok\n", "", 3), ["status: ok\n"]);
    }

    #[test]
    fn the_text_around_a_record_shares_what_the_record_leaves() {
        // 10 bytes of room: the 4 before the record fit, and 6 are left.
        let answer = capped("abcd", "RECORD", &"z".repeat(20), 16);
        assert_eq!(
            answer[0],
            format!("abcdRECORD{}{TRUNCATION_MARKER}", "z".repeat(6))
        );
    }

    #[test]
    fn a_cut_beside_a_record_keeps_whole_characters() {
        let answer = capped(&"🦀".repeat(5), "id", "", 8);
        assert_eq!(answer[0], format!("🦀{TRUNCATION_MARKER}\nid"));
    }
}
