//! Guards that the long help written for a command reaches `--help`
//! (rust-works/jiraiya#553).
//!
//! clap's derive builds a subcommand's help from the doc comment on the enum
//! variant that holds it and, for a variant that wraps a `*Command` struct,
//! from that struct's own doc comment as well. The variant's comment wins, so
//! a long help written on the struct, which is what the first paragraph and the
//! rest of a doc comment are for, never appears: `confluence restore --help`
//! showed one line while `RestoreCommand` had several paragraphs. Nothing
//! fails when that happens, so this scans the source for it: long help goes on
//! the variant, whose doc comment is the one clap reads.

use std::collections::HashMap;
use std::path::Path;

/// A `#[derive(Parser)]` or `#[derive(Args)]` struct.
struct ClapStruct {
    file: String,
    line: usize,
    /// Its doc comment has more than one paragraph, which clap would make its
    /// long help.
    long_help: bool,
}

/// A tuple variant of a `#[derive(Subcommand)]` enum that has a doc comment,
/// and so replaces the help of the type it wraps.
struct DocumentedVariant {
    file: String,
    line: usize,
    name: String,
    wraps: String,
    /// The module the wrapped type is named through, as `read` in
    /// `read::ReadCommand`: what tells apart structs of the same name.
    module: Option<String>,
}

/// Whether the doc comment, as its lines without the `///`, has a blank line
/// between two lines of text: more than one paragraph.
fn has_long_help(doc: &[String]) -> bool {
    let first = doc.iter().position(|line| !line.trim().is_empty());
    let last = doc.iter().rposition(|line| !line.trim().is_empty());
    match (first, last) {
        (Some(first), Some(last)) => doc[first..=last].iter().any(|line| line.trim().is_empty()),
        _ => false,
    }
}

/// The type a tuple variant wraps, from the text inside its parentheses: its
/// last identifier, so `read::ReadCommand` and `Box<ListCommand>` are both
/// found by the name of the struct, and the module before it, if it is named
/// through one.
fn wrapped_type(inner: &str) -> Option<(String, Option<String>)> {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let end = inner.trim_end_matches(|c: char| !is_ident(c)).len();
    let head = &inner[..end];
    let start = head.rfind(|c: char| !is_ident(c)).map_or(0, |at| at + 1);
    let name = &head[start..];
    if name.is_empty() {
        return None;
    }
    let module = head[..start].strip_suffix("::").and_then(|before| {
        let from = before.rfind(|c: char| !is_ident(c)).map_or(0, |at| at + 1);
        let module = &before[from..];
        (!module.is_empty()).then(|| module.to_string())
    });
    Some((name.to_string(), module))
}

/// The name after `keyword` on an item line such as `pub struct Name {`.
fn item_name(line: &str, keyword: &str) -> Option<String> {
    let mut words = line.split_whitespace();
    words.find(|word| *word == keyword)?;
    let name = words.next()?;
    let end = name
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(name.len());
    Some(name[..end].to_string())
}

/// A tuple variant `Name(Type),` as it stands in an enum body: its name and
/// what it wraps.
fn tuple_variant(line: &str) -> Option<(String, String, Option<String>)> {
    let line = line.trim();
    let open = line.find('(')?;
    let name = &line[..open];
    if name.is_empty()
        || !name.chars().next()?.is_uppercase()
        || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    let close = line.rfind(')')?;
    let (wraps, module) = wrapped_type(&line[open + 1..close])?;
    Some((name.to_string(), wraps, module))
}

/// Whether the derive list in `attrs` names `name`, as `derive(Parser)` or
/// `derive(Debug, clap::Subcommand)` do, and not an attribute that only
/// mentions it.
fn derives_trait(attrs: &str, name: &str) -> bool {
    attrs.split("derive(").skip(1).any(|rest| {
        rest.split(')')
            .next()
            .unwrap_or_default()
            .split(',')
            .any(|derived| derived.trim().rsplit("::").next() == Some(name))
    })
}

/// How many more `(` than `)` the line has.
fn paren_balance(line: &str) -> i32 {
    let opens = line.matches('(').count();
    let closes = line.matches(')').count();
    i32::try_from(opens).unwrap_or(0) - i32::try_from(closes).unwrap_or(0)
}

/// Reads one file's structs and its documented tuple variants. The file's
/// `mod tests` is skipped: it holds samples, not commands. Another item
/// marked `#[cfg(test)]`, such as a test-only `mod`, is not that, and what
/// follows it is read.
fn scan(
    file: &str,
    source: &str,
    structs: &mut HashMap<String, Vec<ClapStruct>>,
    variants: &mut Vec<DocumentedVariant>,
) {
    let mut doc: Vec<String> = Vec::new();
    let mut attrs = String::new();
    let mut depth = 0_i32;
    let mut in_subcommand_enum = false;
    let lines: Vec<&str> = source.lines().collect();
    let mut index = 0;
    while index < lines.len() {
        let raw = lines[index];
        let at = index;
        index += 1;
        if raw.starts_with("#[cfg(test)]") {
            let item = lines[at..].iter().find(|next| !next.starts_with("#["));
            if item.is_some_and(|item| item.starts_with("mod tests")) {
                break;
            }
        }
        let line = raw.trim();
        if depth > 0 {
            attrs.push_str(line);
            depth += bracket_balance(line);
            continue;
        }
        if let Some(text) = line.strip_prefix("///") {
            doc.push(text.to_string());
            continue;
        }
        if line.starts_with("//") {
            continue;
        }
        if line.starts_with("#[") {
            attrs.push_str(line);
            depth = bracket_balance(line);
            continue;
        }
        let derives = |name: &str| derives_trait(&attrs, name);
        if let Some(name) = item_name(line, "struct") {
            if derives("Parser") || derives("Args") {
                structs.entry(name).or_default().push(ClapStruct {
                    file: file.to_string(),
                    line: at + 1,
                    long_help: has_long_help(&doc),
                });
            }
        } else if item_name(line, "enum").is_some() {
            in_subcommand_enum = derives("Subcommand");
        } else if raw.starts_with('}') {
            in_subcommand_enum = false;
        } else if in_subcommand_enum && !doc.is_empty() {
            // A variant rustfmt has wrapped over several lines is read whole.
            let mut whole = line.to_string();
            let mut open = paren_balance(line);
            while open > 0 && index < lines.len() {
                whole.push_str(lines[index].trim());
                open += paren_balance(lines[index]);
                index += 1;
            }
            if let Some((name, wraps, module)) = tuple_variant(&whole) {
                variants.push(DocumentedVariant {
                    file: file.to_string(),
                    line: at + 1,
                    name,
                    wraps,
                    module,
                });
            }
        }
        doc.clear();
        attrs.clear();
    }
}

/// How many more `[` than `]` the line has: the attribute it starts is open
/// while this stays above zero.
fn bracket_balance(line: &str) -> i32 {
    let opens = line.matches('[').count();
    let closes = line.matches(']').count();
    i32::try_from(opens).unwrap_or(0) - i32::try_from(closes).unwrap_or(0)
}

/// Every documented subcommand variant that wraps a struct whose own doc
/// comment holds long help, as `(sources scanned, problems)`. `sources` is
/// `(path, text)` for each file.
fn shadowed_long_help(sources: &[(String, String)]) -> (usize, Vec<String>) {
    let mut structs: HashMap<String, Vec<ClapStruct>> = HashMap::new();
    let mut variants = Vec::new();
    for (file, source) in sources {
        scan(file, source, &mut structs, &mut variants);
    }
    let mut problems = Vec::new();
    for variant in &variants {
        let named = structs.get(&variant.wraps).map_or(&[][..], Vec::as_slice);
        // Several commands share a name (`ReadCommand`, `DownloadCommand`). The
        // one wrapped is the one in the module it is named through, or else in
        // the variant's own file; when neither says, any of them may be.
        let by_module: Vec<&ClapStruct> = named
            .iter()
            .filter(|found| {
                variant.module.as_deref().is_some_and(|module| {
                    Path::new(&found.file)
                        .file_stem()
                        .is_some_and(|stem| stem == module)
                })
            })
            .collect();
        let by_file: Vec<&ClapStruct> = named
            .iter()
            .filter(|found| found.file == variant.file)
            .collect();
        let wrapped = if !by_module.is_empty() {
            by_module
        } else if variant.module.is_none() && !by_file.is_empty() {
            by_file
        } else {
            named.iter().collect()
        };
        for long in wrapped.into_iter().filter(|found| found.long_help) {
            problems.push(format!(
                "{}:{}: `{}` has a doc comment, so the long help on `{}` \
                 ({}:{}) never reaches `--help`",
                variant.file, variant.line, variant.name, variant.wraps, long.file, long.line
            ));
        }
    }
    (variants.len(), problems)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Every `.rs` file under `dir`, as `(path, text)`.
    fn read_sources(dir: &Path, out: &mut Vec<(String, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read_sources(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                out.push((path.display().to_string(), text));
            }
        }
    }

    fn check(files: &[&str]) -> (usize, Vec<String>) {
        let sources: Vec<(String, String)> = files
            .iter()
            .enumerate()
            .map(|(i, text)| (format!("f{i}.rs"), (*text).to_string()))
            .collect();
        shadowed_long_help(&sources)
    }

    const LONG_STRUCT: &str = "\
/// Restores a thing.
///
/// A longer paragraph.
#[derive(Parser)]
pub struct RestoreCommand {
    pub id: String,
}
";

    #[test]
    fn long_help_on_a_wrapped_struct_is_found() {
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(restore::RestoreCommand),
}
";
        let (variants, problems) = check(&[LONG_STRUCT, en]);
        assert_eq!(variants, 1);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("f1.rs:4"), "{problems:?}");
        assert!(problems[0].contains("`Restore`"), "{problems:?}");
        assert!(problems[0].contains("`RestoreCommand`"), "{problems:?}");
        assert!(problems[0].contains("f0.rs:5"), "{problems:?}");
    }

    #[test]
    fn a_boxed_struct_is_found_too() {
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(Box<RestoreCommand>),
}
";
        assert_eq!(check(&[LONG_STRUCT, en]).1.len(), 1);
    }

    #[test]
    fn long_help_on_the_variant_is_fine() {
        let short = "\
/// Restores a thing.
#[derive(Parser)]
pub struct RestoreCommand {
    pub id: String,
}
";
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    ///
    /// A longer paragraph.
    Restore(RestoreCommand),
}
";
        let (variants, problems) = check(&[short, en]);
        assert_eq!((variants, problems.len()), (1, 0), "{problems:?}");
    }

    #[test]
    fn commands_of_the_same_name_are_told_apart() {
        let other = "\
/// Downloads another thing.
#[derive(Parser)]
pub struct RestoreCommand {
    pub id: String,
}

#[derive(Subcommand)]
pub enum Other {
    /// Restores another thing.
    Restore(RestoreCommand),
}
";
        // Named through its own module, or found in its own file, the short
        // `RestoreCommand` is the one wrapped; named through the long one's
        // module, that is the one.
        let by_module = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(f0::RestoreCommand),
}
";
        let (variants, problems) = check(&[LONG_STRUCT, other]);
        assert_eq!((variants, problems.len()), (1, 0), "{problems:?}");
        assert_eq!(check(&[LONG_STRUCT, by_module]).1.len(), 1);
        let (_, problems) = check(&[LONG_STRUCT, by_module, other]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("f1.rs:4"), "{problems:?}");
    }

    #[test]
    fn a_variant_without_a_doc_comment_shows_the_struct_help() {
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    Restore(RestoreCommand),
}
";
        assert!(check(&[LONG_STRUCT, en]).1.is_empty());
    }

    #[test]
    fn a_struct_that_is_not_a_clap_command_is_not_one() {
        let plain = "\
/// Restores a thing.
///
/// A longer paragraph.
#[derive(Debug)]
pub struct RestoreCommand {
    pub id: String,
}
";
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(RestoreCommand),
}
";
        assert!(check(&[plain, en]).1.is_empty());
    }

    #[test]
    fn derives_and_docs_around_other_attributes_are_read() {
        let long = "\
/// Restores a thing.
///
/// A longer paragraph.
#[derive(Parser)]
#[command(
    about = \"x\",
)]
// A plain comment between the attributes and the struct.
pub struct RestoreCommand {
    pub id: String,
}
";
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    #[command(visible_alias = \"r\")]
    Restore(RestoreCommand),
}
";
        assert_eq!(check(&[long, en]).1.len(), 1);
    }

    #[test]
    fn an_enum_that_is_not_a_subcommand_is_not_read() {
        let en = "\
#[derive(Debug)]
pub enum Sub {
    /// Restores a thing.
    Restore(RestoreCommand),
}
";
        let (variants, problems) = check(&[LONG_STRUCT, en]);
        assert_eq!((variants, problems.len()), (0, 0));
    }

    #[test]
    fn a_test_only_item_does_not_end_the_scan() {
        let en = "\
#[cfg(test)]
mod helper;

#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(RestoreCommand),
}
";
        assert_eq!(check(&[LONG_STRUCT, en]).1.len(), 1);
    }

    #[test]
    fn a_variant_wrapped_over_several_lines_is_read() {
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(
        restore::RestoreCommand,
    ),
}
";
        assert_eq!(check(&[LONG_STRUCT, en]).1.len(), 1);
    }

    #[test]
    fn only_a_derive_makes_a_clap_command() {
        let mentions = "\
/// Restores a thing.
///
/// A longer paragraph.
#[derive(Debug)]
#[command(about = \"Parser\")]
pub struct RestoreCommand {
    pub id: String,
}
";
        let en = "\
#[derive(clap::Subcommand)]
pub enum Sub {
    /// Restores a thing.
    Restore(RestoreCommand),
}
";
        assert!(check(&[mentions, en]).1.is_empty());
        let (variants, problems) = check(&[LONG_STRUCT, en]);
        assert_eq!((variants, problems.len()), (1, 1), "{problems:?}");
    }

    #[test]
    fn only_a_tuple_variant_that_wraps_a_type_is_read() {
        assert_eq!(wrapped_type(""), None);
        assert_eq!(wrapped_type("(), "), None);
        assert_eq!(tuple_variant("Empty()"), None);
        assert_eq!(tuple_variant("lower(RestoreCommand),"), None);
        assert_eq!(tuple_variant("Unit,"), None);
        assert_eq!(
            tuple_variant("Restore(restore::RestoreCommand),"),
            Some((
                "Restore".to_string(),
                "RestoreCommand".to_string(),
                Some("restore".to_string())
            ))
        );
        // A documented variant with nothing to wrap is passed over.
        let en = "\
#[derive(Subcommand)]
pub enum Sub {
    /// Runs on its own.
    Unit,
    /// Restores a thing.
    Restore(RestoreCommand),
}
";
        let (variants, problems) = check(&[LONG_STRUCT, en]);
        assert_eq!((variants, problems.len()), (1, 1), "{problems:?}");
    }

    #[test]
    fn samples_in_a_test_module_are_not_read() {
        let en = "\
#[cfg(test)]
mod tests {
    #[derive(Subcommand)]
    pub enum Sub {
        /// Restores a thing.
        Restore(RestoreCommand),
    }
}
";
        assert_eq!(check(&[LONG_STRUCT, en]).0, 0);
    }

    #[test]
    fn paragraphs_are_told_from_a_single_one() {
        let doc = |text: &[&str]| text.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(!has_long_help(&doc(&[])));
        assert!(!has_long_help(&doc(&[" One line.", " Wrapped on."])));
        assert!(!has_long_help(&doc(&["", " Padded.", ""])));
        assert!(has_long_help(&doc(&[" One.", "", " Two."])));
    }

    /// The guard itself: no command's long help is shadowed by its variant.
    #[test]
    fn no_command_long_help_is_hidden_by_its_variant() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources = Vec::new();
        read_sources(&src.join("cli"), &mut sources);
        let cli = src.join("cli.rs");
        sources.push((
            cli.display().to_string(),
            std::fs::read_to_string(&cli).unwrap(),
        ));

        let (variants, problems) = shadowed_long_help(&sources);
        // Fewer would mean the scan stopped seeing the commands.
        assert!(variants >= 150, "only {variants} documented variants");
        // The top-level commands, `login` and `log` among them, are in
        // `src/cli.rs`, which has a test-only `mod` before them.
        let mut top = Vec::new();
        let mut unused = HashMap::new();
        scan(
            "cli.rs",
            &std::fs::read_to_string(&cli).unwrap(),
            &mut unused,
            &mut top,
        );
        assert!(top.len() >= 8, "only {} top-level commands", top.len());
        assert!(
            problems.is_empty(),
            "a subcommand variant's doc comment replaces its struct's, so long \
             help written on the struct never reaches `--help`; move its \
             paragraphs onto the variant (#553):\n{}",
            problems.join("\n")
        );
    }
}
