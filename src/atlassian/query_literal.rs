//! Quoting user input as string literals in JQL and CQL.
//!
//! A value placed in a query between bare quotes can end the literal and carry on
//! as query text, so every value jiraiya puts into a query it builds goes through
//! here. Raw `--jql` and `--cql` queries are the caller's own and are sent as
//! they are.

use std::fmt::Write as _;

/// Renders `value` as a quoted JQL string literal.
pub(crate) fn jql_literal(value: &str) -> String {
    let mut literal = String::with_capacity(value.len() + 2);
    literal.push('"');
    for c in value.chars() {
        match c {
            '"' | '\\' => {
                literal.push('\\');
                literal.push(c);
            }
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            // JQL rejects other control characters written as they are.
            c if c.is_control() => {
                let _ = write!(literal, "\\u{:04x}", u32::from(c));
            }
            c => literal.push(c),
        }
    }
    literal.push('"');
    literal
}

/// Renders `value` as a quoted CQL string literal.
///
/// Confluence refuses a literal whose last character is a backslash, however it
/// is escaped, so a space is added after one. No space key ends in a backslash,
/// and a text search ignores both characters.
pub(crate) fn cql_literal(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    let padding = if value.ends_with('\\') { " " } else { "" };
    format!("\"{escaped}{padding}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `literal` is a single quoted string: no quote inside it ends it.
    fn is_one_literal(literal: &str) -> bool {
        let Some(inner) = literal
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
        else {
            return false;
        };
        let mut escaped = false;
        for c in inner.chars() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => return false,
                _ => {}
            }
        }
        !escaped
    }

    #[test]
    fn literals_cannot_be_ended_by_the_value() {
        for value in [
            "",
            "plain",
            "say \"hi\"",
            "\"",
            "\\",
            "trailing\\",
            "\\\"",
            "a\" OR project = \"B",
            "line\nbreak\r\ttab",
        ] {
            assert!(is_one_literal(&jql_literal(value)), "{value:?}");
            assert!(is_one_literal(&cql_literal(value)), "{value:?}");
        }
    }

    #[test]
    fn jql_literal_escapes_quotes_backslashes_and_control_characters() {
        assert_eq!(jql_literal("To Do"), r#""To Do""#);
        assert_eq!(jql_literal(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(jql_literal("a\n\r\t\u{1}b"), r#""a\n\r\t\u0001b""#);
        assert_eq!(jql_literal("x\\"), r#""x\\""#);
    }

    #[test]
    fn cql_literal_never_ends_in_a_backslash() {
        assert_eq!(cql_literal("ENG"), r#""ENG""#);
        assert_eq!(cql_literal(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(cql_literal("x\\"), r#""x\\ ""#);
    }
}
