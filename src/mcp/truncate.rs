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
use serde_norway::{Mapping, Value};

use super::warnings_yaml::warnings_key_len;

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
/// [`DEFAULT_MAX_RESPONSE_BYTES`] (issue #620). It is for reads and dry runs:
/// a tool that writes answers through [`write_result`],
/// [`warned_write_result`], [`opening_record_result`] or
/// [`build_record_result`], so that the cap cannot cut what it did.
pub(crate) fn build_truncated_result(text: String) -> CallToolResult {
    build_record_result(text, 0..0)
}

/// Wraps a YAML list whose entries are oldest first, such as an issue's
/// comments or changes. Over the cap it leaves out whole entries from the
/// oldest end, so the newest are what is returned, still oldest first: a YAML
/// comment on the first line says how many are left out, as does the
/// `older_entries_left_out` of the truncation payload. A newest entry that is
/// too big on its own is cut as [`build_truncated_result`] cuts.
pub(crate) fn newest_entries_result(yaml: String) -> CallToolResult {
    newest_entries_result_with(yaml, response_cap())
}

/// [`newest_entries_result`] for the list of `{key, entries}` that several
/// issues' changelogs are: every issue keeps the same number of its newest
/// changes, the most that fits, and each one cut says how many older changes
/// it lost in `older_left_out`.
pub(crate) fn newest_entries_per_issue_result(yaml: String) -> CallToolResult {
    newest_entries_per_issue_result_with(yaml, response_cap())
}

fn newest_entries_result_with(yaml: String, limit: usize) -> CallToolResult {
    if limit == 0 || yaml.len() <= limit {
        return CallToolResult::success(vec![Content::text(yaml)]);
    }
    let Some(items) = yaml_list(&yaml) else {
        return build_record_result_with(yaml, 0..0, limit);
    };
    let render = |dropped: usize| -> Option<String> {
        let header = match dropped {
            0 => "# [output truncated] The newest entry is too long for the response cap.\n"
                .to_string(),
            _ => format!(
                "# [output truncated] The {dropped} oldest entries are left out to fit the \
                 response cap; the newest follow.\n"
            ),
        };
        let kept = serde_norway::to_string(&items[dropped..]).ok()?;
        Some(header + &kept)
    };
    // The fewest dropped that fits, short of dropping the newest.
    let (mut low, mut high) = (0, items.len() - 1);
    while low < high {
        let middle = low + (high - low) / 2;
        if render(middle).is_some_and(|text| text.len() <= limit) {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    match render(low) {
        Some(text) => cut_from_the_oldest(text, yaml.len(), limit, low),
        None => build_record_result_with(yaml, 0..0, limit),
    }
}

fn newest_entries_per_issue_result_with(yaml: String, limit: usize) -> CallToolResult {
    if limit == 0 || yaml.len() <= limit {
        return CallToolResult::success(vec![Content::text(yaml)]);
    }
    let Some(issues) = yaml_list(&yaml) else {
        return build_record_result_with(yaml, 0..0, limit);
    };
    let entries_of = |issue: &Value| issue.get("entries").and_then(Value::as_sequence).cloned();
    let most = issues
        .iter()
        .filter_map(|issue| entries_of(issue).map(|entries| entries.len()))
        .max()
        .unwrap_or(0);
    // The listing with at most `keep` entries per issue, and how many that
    // leaves out.
    let render = |keep: usize| -> Option<(String, usize)> {
        let mut left_out = 0;
        let cut: Vec<Value> = issues
            .iter()
            .map(|issue| match (issue.get("key"), entries_of(issue)) {
                (Some(key), Some(entries)) if entries.len() > keep => {
                    let older = entries.len() - keep;
                    left_out += older;
                    let mut cut = Mapping::new();
                    cut.insert("key".into(), key.clone());
                    cut.insert("older_left_out".into(), older.into());
                    cut.insert("entries".into(), Value::Sequence(entries[older..].to_vec()));
                    Value::Mapping(cut)
                }
                _ => issue.clone(),
            })
            .collect();
        let mut header = "# [output truncated] Older entries are left out to fit the response \
                          cap; `older_left_out` says how many for each issue cut.\n"
            .to_string();
        let kept = serde_norway::to_string(&cut).ok()?;
        if header.len() + kept.len() > limit {
            header.push_str("# The listing is still too long, so its end is cut too.\n");
        }
        Some((header + &kept, left_out))
    };
    // The most entries per issue that fits, and at least the newest.
    let (mut low, mut high) = (1, most.max(1));
    while low < high {
        let middle = high - (high - low) / 2;
        if render(middle).is_some_and(|(text, _)| text.len() <= limit) {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    match render(low) {
        // With no older entry to leave out, only the end can be cut.
        Some((text, left_out)) if left_out > 0 => {
            cut_from_the_oldest(text, yaml.len(), limit, left_out)
        }
        _ => build_record_result_with(yaml, 0..0, limit),
    }
}

/// The items of `yaml`, when it is a list that has any.
fn yaml_list(yaml: &str) -> Option<Vec<Value>> {
    serde_norway::from_str::<Vec<Value>>(yaml)
        .ok()
        .filter(|items| !items.is_empty())
}

/// The answer `text`, a listing without `older` of its older entries, cut
/// further should it still not fit, with the truncation payload.
fn cut_from_the_oldest(
    text: String,
    original_bytes: usize,
    limit: usize,
    older: usize,
) -> CallToolResult {
    let (body, _) = truncate_response(text, limit);
    let marker = json!({
        "truncated": true,
        "original_bytes": original_bytes,
        "limit_bytes": limit,
        "older_entries_left_out": older,
    });
    CallToolResult::success(vec![Content::text(body), Content::text(marker.to_string())])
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

/// Wraps the answer of a tool that writes, when its size is bounded by what the
/// call gave: a `dry_run`'s preview, which wrote nothing, is capped as any
/// answer is ([`build_truncated_result`]); otherwise all of it is the record
/// (see [`confirmation_result`]). A call that only read, such as a listing by a
/// tool that also writes, counts as a dry run.
pub(crate) fn write_result(dry_run: bool, text: String) -> CallToolResult {
    if dry_run {
        build_truncated_result(text)
    } else {
        confirmation_result(text)
    }
}

/// [`write_result`] for YAML that may open with the `warnings` key of
/// [`prepend_warnings_key`](super::warnings_yaml::prepend_warnings_key): the cap
/// cuts only that list, and what follows it is the record.
pub(crate) fn warned_write_result(dry_run: bool, yaml: String) -> CallToolResult {
    if dry_run {
        return build_truncated_result(yaml);
    }
    let record = warnings_key_len(&yaml)..yaml.len();
    build_record_result(yaml, record)
}

/// [`write_result`] for an answer that says what was written in its first
/// `lines` lines, and then echoes content (a comment's body, a description):
/// the cap never cuts those lines, and cuts the rest.
pub(crate) fn opening_record_result(dry_run: bool, lines: usize, text: String) -> CallToolResult {
    if dry_run {
        return build_truncated_result(text);
    }
    let record = text.split_inclusive('\n').take(lines).map(str::len).sum();
    build_record_result(text, 0..record)
}

/// The most bytes [`shorten_reason`] keeps of one reason for a failure.
const MAX_REASON_BYTES: usize = 2000;

/// Shortens `reason`, why something failed, for the record of a write: the
/// cap does not bound a record, and a reason that quotes a response body, such
/// as a gateway's error page, or joins every error of a task, can be of any
/// size.
pub(crate) fn shorten_reason(reason: &mut String) {
    *reason = truncate_response(std::mem::take(reason), MAX_REASON_BYTES).0;
}

/// Wraps a document that the caller may edit and write back — the output of
/// `jira_read`, `jira_read_many`, `jira_comment_read`, `jira_workflow_export`,
/// `confluence_read`, `confluence_blog_read`, `confluence_template_read` and
/// `atlassian_convert` —
/// in a `CallToolResult` without the response cap: a document cut short would,
/// once written back, delete the rest of the issue, comment, workflow or page. A read's
/// `*_to_file` sibling, such as `jira_read_to_file`, keeps a large one out of
/// the caller's context instead.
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
    use crate::mcp::server::JiraiyaServer;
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
    /// [`build_record_result`] or one of the functions over it for the record
    /// of a write, or by [`whole_document_result`] for a document the caller
    /// may write back.
    /// The entries `#1` to `#count`, oldest first, as a YAML list.
    fn entries(count: usize) -> String {
        let entries: Vec<_> = (1..=count)
            .map(|n| json!({"id": n.to_string(), "body": "x".repeat(40)}))
            .collect();
        serde_norway::to_string(&entries).unwrap()
    }

    /// The IDs in a cut listing, which must still be YAML.
    fn ids(text: &str) -> Vec<String> {
        yaml_list(text)
            .unwrap()
            .iter()
            .map(|entry| entry.get("id").unwrap().as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_long_list_keeps_its_newest_entries_oldest_first() {
        let yaml = entries(50);
        let bytes = yaml.len();
        let result = newest_entries_result_with(yaml, 600);
        let answer = texts(&result);
        assert!(answer[0].len() <= 600, "{}", answer[0].len());
        let kept = ids(&answer[0]);
        let dropped = 50 - kept.len();
        assert!(kept.len() > 1, "{kept:?}");
        let newest: Vec<String> = (dropped + 1..=50).map(|n| n.to_string()).collect();
        assert_eq!(kept, newest);
        assert!(
            answer[0].starts_with(&format!(
                "# [output truncated] The {dropped} oldest entries are left out"
            )),
            "{}",
            answer[0]
        );
        let marker: serde_json::Value = serde_json::from_str(&answer[1]).unwrap();
        assert_eq!(
            marker,
            json!({
                "truncated": true,
                "original_bytes": bytes,
                "limit_bytes": 600,
                "older_entries_left_out": dropped,
            })
        );
    }

    #[test]
    fn a_list_that_fits_or_is_not_capped_is_left_alone() {
        let yaml = entries(3);
        for limit in [0, yaml.len()] {
            let result = newest_entries_result_with(yaml.clone(), limit);
            assert_eq!(texts(&result), std::slice::from_ref(&yaml));
            let result = newest_entries_per_issue_result_with(yaml.clone(), limit);
            assert_eq!(texts(&result), std::slice::from_ref(&yaml));
        }
    }

    #[test]
    fn a_newest_entry_too_long_by_itself_is_cut_and_said_to_be() {
        for count in [1, 3] {
            let entries: Vec<_> = (1..=count)
                .map(|n| json!({"body": format!("entry {n} {}", "x".repeat(500))}))
                .collect();
            let yaml = serde_norway::to_string(&entries).unwrap();
            let result = newest_entries_result_with(yaml, 200);
            let answer = texts(&result);
            assert!(answer[0].ends_with(TRUNCATION_MARKER), "{}", answer[0]);
            assert!(
                answer[0].contains(&format!("entry {count} x")),
                "{}",
                answer[0]
            );
            assert!(answer[1].contains(r#""truncated":true"#), "{}", answer[1]);
        }
    }

    #[test]
    fn every_issue_keeps_its_newest_entries() {
        let entry = |n: usize| json!({"id": n.to_string(), "body": "x".repeat(40)});
        let yaml = serde_norway::to_string(&json!([
            {"key": "A-1", "entries": (1..=30).map(entry).collect::<Vec<_>>()},
            {"key": "A-2", "error": "no such issue"},
            {"key": "A-3", "entries": [entry(100)]},
            {"key": "A-4", "entries": (200..=230).map(entry).collect::<Vec<_>>()},
        ]))
        .unwrap();
        let result = newest_entries_per_issue_result_with(yaml, 900);
        let answer = texts(&result);
        assert!(answer[0].len() <= 900, "{}", answer[0].len());
        let issues = yaml_list(&answer[0]).unwrap();
        let kept = |index: usize| {
            issues[index]
                .get("entries")
                .and_then(Value::as_sequence)
                .unwrap()
                .iter()
                .map(|e| e.get("id").unwrap().as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let each = kept(0).len();
        assert!(each > 1, "{}", answer[0]);
        assert_eq!(kept(0).last().unwrap(), "30");
        assert_eq!(kept(3).last().unwrap(), "230");
        assert_eq!(kept(3).len(), each);
        assert_eq!(kept(2), ["100"]);
        assert!(issues[1].get("error").is_some());
        assert!(issues[2].get("older_left_out").is_none());
        assert_eq!(
            issues[0].get("older_left_out").and_then(Value::as_u64),
            Some(30 - each as u64)
        );
        assert!(
            answer[1].contains(&format!(
                r#""older_entries_left_out":{}"#,
                30 - each + 31 - each
            )),
            "{}",
            answer[1]
        );
    }

    #[test]
    fn issues_with_no_older_entry_to_leave_out_are_cut_at_the_end() {
        let issues: Vec<_> = (1..=20)
            .map(|n| json!({"key": format!("A-{n}"), "entries": [{"id": n.to_string()}]}))
            .collect();
        let yaml = serde_norway::to_string(&issues).unwrap();
        let bytes = yaml.len();
        let result = newest_entries_per_issue_result_with(yaml.clone(), 100);
        let answer = texts(&result);
        assert_eq!(answer[0], format!("{}{TRUNCATION_MARKER}", &yaml[..100]));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&answer[1]).unwrap(),
            json!({"truncated": true, "original_bytes": bytes, "limit_bytes": 100})
        );
    }

    /// One change each still too long: the header says both cuts.
    #[test]
    fn issues_still_too_long_with_one_entry_each_say_the_end_is_cut() {
        let issues: Vec<_> = (1..=20)
            .map(|n| json!({"key": format!("A-{n}"), "entries": [{"id": "1"}, {"id": "2"}]}))
            .collect();
        let yaml = serde_norway::to_string(&issues).unwrap();
        let answer = texts(&newest_entries_per_issue_result_with(yaml, 400));
        assert!(answer[0].contains("its end is cut too"), "{}", answer[0]);
        assert!(
            answer[1].contains(r#""older_entries_left_out":20"#),
            "{}",
            answer[1]
        );
    }

    #[test]
    fn text_that_is_no_list_is_cut_at_its_end() {
        for text in [
            "not: a list\n".repeat(20),
            "[]".to_string() + &" ".repeat(200),
        ] {
            for result in [
                newest_entries_result_with(text.clone(), 50),
                newest_entries_per_issue_result_with(text.clone(), 50),
            ] {
                let answer = texts(&result);
                assert!(answer[0].starts_with(&text[..2]), "{}", answer[0]);
                assert!(answer[0].ends_with(TRUNCATION_MARKER), "{}", answer[0]);
            }
        }
    }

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
            ("mcp/confluence_storage.rs", 1),
            ("mcp/confluence_template_tools.rs", 1),
            ("mcp/confluence_tools.rs", 1),
            ("mcp/jira_core_tools.rs", 3),
            ("mcp/jira_workflow_screen_tools.rs", 1),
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

    /// The functions of this file that keep the record of a write.
    const RECORD_BUILDERS: [&str; 5] = [
        "build_record_result",
        "confirmation_result",
        "write_result",
        "warned_write_result",
        "opening_record_result",
    ];

    /// Functions of other files of `src/mcp` that answer a write through one of
    /// [`RECORD_BUILDERS`], each with its file.
    const RECORD_WRAPPERS: [(&str, &str); 11] = [
        ("mcp/confluence_bulk_tools.rs", "bulk_tool_result"),
        ("mcp/confluence_space_tools.rs", "space_delete_result"),
        ("mcp/confluence_state_tools.rs", "archive_result"),
        ("mcp/confluence_tools.rs", "change_result"),
        ("mcp/confluence_tools.rs", "copy_tool_result"),
        ("mcp/jira_field_tools.rs", "field_change_result"),
        ("mcp/jira_bulk_tools.rs", "submitted_result"),
        ("mcp/jira_filter_share_tools.rs", "share_added_result"),
        ("mcp/jira_filter_tools.rs", "filter_change_result"),
        ("mcp/jira_screen_tools.rs", "screen_change_result"),
        ("mcp/patch_tools.rs", "patch_result"),
    ];

    /// The tools that are not annotated read-only because they write local
    /// files, and that write nothing to the site: their answers are capped as a
    /// read's are. No tool that writes to the site belongs here.
    const LOCAL_FILE_TOOLS: [&str; 8] = [
        "confluence_attachment_download",
        "confluence_blog_read_to_file",
        "confluence_download",
        "confluence_read_to_file",
        "jira_attachment_download",
        "jira_attachment_images",
        "jira_read_to_file",
        "jira_workflow_export_to_file",
    ];

    /// A `#[tool]` handler, as the source declares it.
    struct Handler {
        name: String,
        read_only: bool,
        /// From its `fn` line to the brace that closes it.
        body: String,
    }

    /// The `#[tool]` handlers in `code`, formatted by rustfmt: the brace that
    /// closes a function is on a line of its own, indented as its attribute is.
    fn tool_handlers(code: &str) -> Vec<Handler> {
        let mut handlers = Vec::new();
        let mut lines = code.lines();
        while let Some(line) = lines.next() {
            let attribute = line.trim_start();
            if !attribute.starts_with("#[tool(") && attribute != "#[tool]" {
                continue;
            }
            let indent = &line[..line.len() - attribute.len()];
            let closing = format!("{indent}}}");
            let mut read_only = false;
            let mut body = String::new();
            let mut name = None;
            for line in std::iter::once(line).chain(lines.by_ref()) {
                if name.is_none() {
                    read_only |= line.trim_start().starts_with("read_only_hint = true");
                    let declared = line.trim_start().trim_start_matches("pub ");
                    let declared = declared.trim_start_matches("async ");
                    name = declared
                        .strip_prefix("fn ")
                        .and_then(|rest| rest.split_once('('))
                        .map(|(name, _)| name.to_string());
                    if name.is_none() {
                        continue;
                    }
                }
                body.push_str(line);
                body.push('\n');
                if line == closing {
                    break;
                }
            }
            handlers.push(Handler {
                name: name.unwrap_or_default(),
                read_only,
                body,
            });
        }
        handlers
    }

    /// Whether `code` calls the function `name`.
    fn calls(code: &str, name: &str) -> bool {
        let call = format!("{name}(");
        code.match_indices(&call).any(|(at, _)| {
            !code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_')
                && !code[..at].ends_with("fn ")
        })
    }

    /// Whether `handler` answers through a function that keeps the record of a
    /// write.
    fn keeps_a_record(handler: &Handler) -> bool {
        RECORD_BUILDERS
            .into_iter()
            .chain(RECORD_WRAPPERS.map(|(_, name)| name))
            .any(|name| calls(&handler.body, name))
    }

    /// Issue #636: the cap could cut the new key or version a write reported,
    /// and a caller that lost it might write again. Every tool not annotated
    /// read-only answers through a function that keeps that record.
    #[test]
    fn every_write_tool_keeps_its_record() {
        let handlers: Vec<Handler> = mcp_sources()
            .iter()
            .flat_map(|source| tool_handlers(&source.code))
            .collect();
        let mut writes: Vec<&str> = handlers
            .iter()
            .filter(|handler| !handler.read_only)
            .map(|handler| handler.name.as_str())
            .collect();
        writes.sort_unstable();

        // The scan sees every tool the server registers as a write.
        let mut registered: Vec<String> = JiraiyaServer::new()
            .tool_router
            .list_all()
            .into_iter()
            .filter(|tool| {
                tool.annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
                    != Some(true)
            })
            .map(|tool| tool.name.into_owned())
            .collect();
        registered.sort_unstable();
        assert_eq!(writes, registered);

        let capped_as_reads: Vec<&str> = handlers
            .iter()
            .filter(|handler| !handler.read_only && !keeps_a_record(handler))
            .map(|handler| handler.name.as_str())
            .collect();
        let mut unexpected = capped_as_reads.clone();
        unexpected.retain(|name| !LOCAL_FILE_TOOLS.contains(name));
        assert!(
            unexpected.is_empty(),
            "the response cap can cut what these tools wrote; answer them with a function of \
             mcp/truncate.rs that keeps the record of a write, such as `write_result`: \
             {unexpected:?}"
        );
        for name in LOCAL_FILE_TOOLS {
            assert!(
                capped_as_reads.contains(&name),
                "{name} is listed as writing only local files, but is no tool that is capped as a \
                 read"
            );
        }
    }

    #[test]
    fn a_record_wrapper_keeps_the_record() {
        let sources = mcp_sources();
        for (file, name) in RECORD_WRAPPERS {
            let source = sources.iter().find(|source| source.rel == file).unwrap();
            let start = source.code.find(&format!("fn {name}(")).unwrap();
            let body = &source.code[start..];
            let body = &body[..body.find("\n}\n").unwrap()];
            assert!(
                RECORD_BUILDERS
                    .into_iter()
                    .any(|builder| calls(body, builder)),
                "{file}: `{name}` does not keep the record of a write"
            );
        }
    }

    #[test]
    fn the_guard_tells_a_write_that_loses_its_record() {
        let code = [
            "impl S {",
            "    #[tool(",
            "        annotations(",
            "            read_only_hint = true,",
            "        )",
            "    )]",
            "    pub async fn read(&self) -> Result<CallToolResult, McpError> {",
            "        Ok(build_truncated_result(text))",
            "    }",
            "    #[tool(description = \"x\")]",
            "    async fn lost(&self) -> Result<CallToolResult, McpError> {",
            "        if x {",
            "        }",
            "        Ok(overwrite_result(build_truncated_result(text)))",
            "    }",
            "    #[tool(",
            "        annotations(",
            "            read_only_hint = false,",
            "        )",
            "    )]",
            "    pub async fn kept(&self) -> Result<CallToolResult, McpError> {",
            "        Ok(write_result(false, text))",
            "    }",
            "    fn write_result() {}",
            "}",
        ]
        .join("\n");
        let found: Vec<(String, bool, bool)> = tool_handlers(&code)
            .iter()
            .map(|handler| {
                (
                    handler.name.clone(),
                    handler.read_only,
                    keeps_a_record(handler),
                )
            })
            .collect();
        let expected = [
            ("read", true, false),
            ("lost", false, false),
            ("kept", false, true),
        ]
        .map(|(name, read_only, kept)| (name.to_string(), read_only, kept));
        assert_eq!(found, expected);
    }

    #[test]
    fn a_write_is_whole_and_its_dry_run_capped() {
        let _cap = capping::cap_responses_at(4);
        assert_eq!(
            texts(&write_result(false, "status: ok\n".into())),
            ["status: ok\n"]
        );
        assert_eq!(
            capping::cut_answer(&write_result(true, "dry_run: true\n".into())),
            format!("dry_{TRUNCATION_MARKER}")
        );
    }

    #[test]
    fn the_warnings_a_write_opens_with_are_cut_to_keep_the_rest() {
        let _cap = capping::cap_responses_at(30);
        let yaml =
            "warnings:\n- \"a long warning about the write\"\n- \"b\"\nkey: PROJ-7\nid: '7'\n";
        let answer = capping::cut_answer(&warned_write_result(false, yaml.into()));
        assert!(
            answer.ends_with(&format!("{TRUNCATION_MARKER}\nkey: PROJ-7\nid: '7'\n")),
            "{answer}"
        );
        assert!(answer.starts_with("warnings:\n"), "{answer}");

        let preview = capping::cut_answer(&warned_write_result(true, yaml.into()));
        assert!(!preview.contains("PROJ-7"), "{preview}");
        // Without warnings, all of it is the record.
        let plain = "key: PROJ-7\nself_url: https://example.atlassian.net/7\n";
        assert_eq!(texts(&warned_write_result(false, plain.into())), [plain]);
    }

    #[test]
    fn the_opening_lines_of_a_write_are_whole_and_the_rest_capped() {
        let _cap = capping::cap_responses_at(4);
        let yaml = "status: ok\nid: '10'\ncomment: a long comment\n";
        assert_eq!(
            capping::cut_answer(&opening_record_result(false, 2, yaml.into())),
            format!("status: ok\nid: '10'\n{TRUNCATION_MARKER}")
        );
        let preview = capping::cut_answer(&opening_record_result(true, 2, yaml.into()));
        assert_eq!(preview, format!("stat{TRUNCATION_MARKER}"));
        // An answer of fewer lines is all record.
        assert_eq!(
            texts(&opening_record_result(false, 2, "Updated PROJ-1.".into())),
            ["Updated PROJ-1."]
        );
    }

    #[test]
    fn a_long_reason_is_shortened_and_a_short_one_kept() {
        let mut reason = "HTTP 404".to_string();
        shorten_reason(&mut reason);
        assert_eq!(reason, "HTTP 404");
        let mut reason = "x".repeat(MAX_REASON_BYTES * 3);
        shorten_reason(&mut reason);
        assert_eq!(
            reason,
            format!("{}{TRUNCATION_MARKER}", "x".repeat(MAX_REASON_BYTES))
        );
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
