//! Warnings as a YAML `warnings:` list, in the shape every MCP result uses.
//!
//! The server returns the warnings a call reports through
//! [`crate::atlassian::warnings`] as a content block of their own
//! ([`warnings_block`]). A tool whose result is a YAML document, such as a
//! dry-run preview, carries its own warnings inside that document instead
//! ([`prepend_warnings_key`]), so the result still parses as one YAML document
//! (issue #340).
//!
//! The notes of what a call did ([`crate::atlassian::warnings::note`]) are a
//! block of the same shape under `notes:` ([`notes_block`]).

/// The most warnings a result lists; a last entry counts the rest.
const MAX_WARNINGS: usize = 50;

/// `warnings` as a YAML document with one key, `warnings`, listing at most
/// [`MAX_WARNINGS`] of them. Each is a double-quoted YAML string.
pub(super) fn warnings_block(warnings: &[String]) -> String {
    listed(warnings, MAX_WARNINGS)
}

/// `notes` as a YAML document with one key, `notes`, listing each as a
/// double-quoted YAML string.
pub(super) fn notes_block(notes: &[String]) -> String {
    let mut block = String::from("notes:\n");
    for note in notes {
        block.push_str(&format!("- {}\n", yaml_quoted(note)));
    }
    block
}

/// Adds `warnings` to `yaml`, a YAML mapping without a `warnings` key, as a
/// first key, `warnings`, listing every one of them, each a double-quoted YAML
/// string: a tool's own warnings are as many as the `warning:` lines of the
/// call it previews, so none is cut. They come first so they are seen first,
/// and so the response size cap, which cuts the end of a long result, leaves
/// them. Without warnings, `yaml` is returned as it is; with them, a `---`
/// line that opens it goes, so that the two stay one document.
pub(super) fn prepend_warnings_key(warnings: &[String], yaml: String) -> String {
    if warnings.is_empty() {
        return yaml;
    }
    listed(warnings, usize::MAX) + yaml.strip_prefix("---\n").unwrap_or(&yaml)
}

/// The bytes of the `warnings` key that [`prepend_warnings_key`] put at the
/// start of `yaml`, its entries included; 0 when `yaml` opens with none.
pub(super) fn warnings_key_len(yaml: &str) -> usize {
    let Some(entries) = yaml.strip_prefix(WARNINGS_KEY) else {
        return 0;
    };
    // Each entry is one line, as `yaml_quoted` escapes every line break.
    let entries: usize = entries
        .split_inclusive('\n')
        .take_while(|line| line.starts_with("- "))
        .map(str::len)
        .sum();
    WARNINGS_KEY.len() + entries
}

/// The line that opens a `warnings:` key.
const WARNINGS_KEY: &str = "warnings:\n";

/// A `warnings:` key listing at most `max` of `warnings`, and a last entry
/// counting the rest.
fn listed(warnings: &[String], max: usize) -> String {
    let mut block = String::from(WARNINGS_KEY);
    for warning in warnings.iter().take(max) {
        block.push_str(&format!("- {}\n", yaml_quoted(warning)));
    }
    if warnings.len() > max {
        let more = format!("and {} more warnings", warnings.len() - max);
        block.push_str(&format!("- {}\n", yaml_quoted(&more)));
    }
    block
}

/// `text` as a double-quoted YAML scalar. A line break, a control character,
/// a line or paragraph separator and a non-character are escaped, since YAML
/// folds the first and does not allow the others in a scalar.
fn yaml_quoted(text: &str) -> String {
    let mut quoted = String::from('"');
    for c in text.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            c if c.is_control()
                || matches!(
                    c,
                    '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}'
                ) =>
            {
                quoted.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// Parses `text` as one YAML document, returning it with the strings of its
/// `warnings` list (none when it has no such key). Panics when `text` is not
/// YAML, or `warnings` is not a list of strings.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) fn parse_with_warnings(text: &str) -> (serde_norway::Value, Vec<String>) {
    let parsed: serde_norway::Value = serde_norway::from_str(text)
        .unwrap_or_else(|err| panic!("not one YAML document ({err}):\n{text}"));
    let warnings = parsed.get("warnings").map_or_else(Vec::new, |listed| {
        listed
            .as_sequence()
            .expect("`warnings` is a list")
            .iter()
            .map(|warning| warning.as_str().expect("a warning is a string").to_string())
            .collect()
    });
    (parsed, warnings)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_warning_reads_back_as_written() {
        let odd = "a \"quote\", a \\ backslash, a\nline, a\ttab, \u{85}, \u{2028}, \u{feff}, \u{ffff}, \u{1}, é";
        let block = warnings_block(&[odd.to_string(), "plain".to_string()]);
        let parsed: serde_norway::Value = serde_norway::from_str(&block).unwrap();
        assert_eq!(parsed["warnings"][0].as_str(), Some(odd), "{block}");
        assert_eq!(parsed["warnings"][1].as_str(), Some("plain"), "{block}");
        assert_eq!(block.lines().count(), 3, "{block}");
    }

    #[test]
    fn notes_are_listed_under_their_own_key() {
        let parsed: serde_norway::Value =
            serde_norway::from_str(&notes_block(&["a \"b\"\nc".to_string()])).unwrap();
        assert_eq!(parsed["notes"][0].as_str(), Some("a \"b\"\nc"));
        assert!(parsed.get("warnings").is_none());
    }

    #[test]
    fn a_long_list_of_warnings_is_cut_short() {
        let many: Vec<String> = (0..MAX_WARNINGS + 7).map(|i| format!("w{i}")).collect();
        let parsed: serde_norway::Value = serde_norway::from_str(&warnings_block(&many)).unwrap();
        let listed = parsed["warnings"].as_sequence().unwrap();
        assert_eq!(listed.len(), MAX_WARNINGS + 1);
        assert_eq!(listed[MAX_WARNINGS].as_str(), Some("and 7 more warnings"));
        let exact: Vec<String> = many[..MAX_WARNINGS].to_vec();
        assert!(!warnings_block(&exact).contains("more warnings"));
    }

    /// The shape before issue #340, two `warning:` lines in front of the YAML,
    /// is not one YAML document, which the tests' parser reports.
    #[test]
    #[should_panic(expected = "not one YAML document")]
    fn warning_lines_in_front_of_yaml_do_not_parse() {
        parse_with_warnings("warning: a\nwarning: b\ndry_run: true\n");
    }

    #[test]
    fn a_tools_own_warnings_are_all_listed() {
        let many: Vec<String> = (0..MAX_WARNINGS + 7).map(|i| format!("w{i}")).collect();
        let (parsed, listed) = parse_with_warnings(&prepend_warnings_key(&many, "a: 1\n".into()));
        assert_eq!(listed, many);
        assert_eq!(parsed["a"].as_u64(), Some(1));
    }

    #[test]
    fn without_warnings_the_yaml_is_unchanged() {
        assert_eq!(prepend_warnings_key(&[], "a: 1\n".to_string()), "a: 1\n");
        let (parsed, warnings) = parse_with_warnings("a: 1\n");
        assert_eq!(parsed["a"].as_u64(), Some(1));
        assert!(warnings.is_empty());
    }

    #[test]
    fn warnings_join_the_yaml_document_as_its_first_key() {
        let warnings = [
            "the page was not read (HTTP 401: unauthorized); only the input was checked"
                .to_string(),
            "the link \"a: b\" # c points to 'nowhere'".to_string(),
            "warning: a third".to_string(),
        ];
        let yaml = serde_norway::to_string(&serde_json::json!({
            "dry_run": true,
            "method": "PUT",
            "path": "/wiki/api/v2/pages/123",
            "body": {"title": "T: #1"},
        }))
        .unwrap();

        let text = prepend_warnings_key(&warnings, yaml);

        assert!(text.starts_with("warnings:\n"), "{text}");
        let (parsed, listed) = parse_with_warnings(&text);
        assert_eq!(listed, warnings);
        assert_eq!(parsed["dry_run"].as_bool(), Some(true), "{text}");
        assert_eq!(parsed["method"].as_str(), Some("PUT"), "{text}");
        assert_eq!(parsed["body"]["title"].as_str(), Some("T: #1"), "{text}");
    }

    #[test]
    fn a_document_marker_gives_way_to_the_warnings() {
        let text = prepend_warnings_key(&["w".to_string()], "---\nok: true".to_string());
        assert_eq!(text, "warnings:\n- \"w\"\nok: true");
    }

    #[test]
    fn the_length_of_the_warnings_key_ends_where_the_document_goes_on() {
        let yaml = "key: PROJ-1\n";
        for warnings in [vec![], vec!["- a\nline".to_string(), "b".to_string()]] {
            let text = prepend_warnings_key(&warnings, yaml.to_string());
            assert_eq!(&text[warnings_key_len(&text)..], yaml, "{text}");
        }
        // A list under another key is not warnings.
        assert_eq!(warnings_key_len("clones:\n- a\n"), 0);
    }
}
