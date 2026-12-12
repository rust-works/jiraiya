//! ADF per-context mark allow-lists and per-mark attribute schemas.
//!
//! Validates the `marks` array on each ADF node against:
//!
//! 1. **Allow-list by node.** Marks on a `text` node are checked against
//!    the *parent* container's text-mark allow-list — e.g. any text mark is
//!    fine on text inside `paragraph` or `heading`, none on text inside
//!    `codeBlock`. Marks on every other inline node (mention,
//!    inlineExtension, hardBreak, …) are checked against that node type's
//!    own list, whatever its parent. Marks on a *block* node (paragraph,
//!    heading, tableCell, …) are checked against that node type's
//!    block-mark allow-list.
//!
//! 2. **Per-mark attribute schema.** Re-uses the
//!    [`crate::atlassian::adf_attr_schema::AttrSchema`] /
//!    [`crate::atlassian::adf_attr_schema::AttrType`] machinery from the
//!    second sub-PR. `link.href` must be a string, `subsup.type` must be
//!    `sub` or `sup`, etc.
//!
//! # Source of truth
//!
//! Lists are transcribed from
//! `packages/adf-schema/src/schema/marks/<mark>.ts` and the per-node
//! `inlineContent` / `marks` declarations in the upstream tarball pinned by
//! [`crate::atlassian::adf_schema::SCHEMA_VERSION`]. Mark groups (e.g.
//! `formatting`) are flattened into per-context allow-lists for direct
//! lookup; the trade-off (a slightly larger table vs. a runtime group
//! resolver) is the same one ADR-0023 made for content models.
//!
//! # Forward compatibility
//!
//! - Unknown parent / node types: no mark validation runs (permissive).
//! - Unknown mark types under known parents: flagged as
//!   [`crate::atlassian::adf_schema::AdfSchemaViolation::DisallowedMark`].
//!   `unsupportedMark` (the round-trip preservation wrapper for marks) is
//!   accepted everywhere via the same escape-hatch convention as
//!   `unsupportedBlock` / `unsupportedInline`.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

use crate::atlassian::adf_attr_schema::{AttrPresence, AttrSchema, AttrType};
use crate::atlassian::adf_schema::AdfSchemaViolation;

// -----------------------------------------------------------------------------
// Mark allow-lists by context
// -----------------------------------------------------------------------------

/// Inline marks shared by most inline-content containers (paragraph,
/// taskItem, decisionItem, caption).
const STD_INLINE_MARKS: &[&str] = &[
    "annotation",
    "backgroundColor",
    "code",
    "em",
    "link",
    "strike",
    "strong",
    "subsup",
    "textColor",
    "underline",
];

/// `codeBlock` text accepts no marks — code blocks are literal text.
const CODE_BLOCK_INLINE_MARKS: &[&str] = &[];

/// Block-level marks per block node type.
const PARAGRAPH_BLOCK_MARKS: &[&str] = &["alignment", "fontSize", "indentation"];
const HEADING_BLOCK_MARKS: &[&str] = &["alignment", "indentation"];
const TABLE_CELL_BLOCK_MARKS: &[&str] = &["backgroundColor", "border"];
const TABLE_HEADER_BLOCK_MARKS: &[&str] = &["backgroundColor", "border"];
/// A block that takes no marks at all.
const NO_BLOCK_MARKS: &[&str] = &[];
/// A block whose only mark is `breakout` (a wide or full-width block).
const BREAKOUT_BLOCK_MARKS: &[&str] = &["breakout"];

// -----------------------------------------------------------------------------
// Inline-mark combination groups (issue #1047)
// -----------------------------------------------------------------------------

/// Marks permitted together on a *monospace* text node, transcribed from the
/// `code_inline_node` variant in the pinned upstream schema
/// (`assets/adf-schema/full.json`).
const CODE_INLINE_MARK_GROUP: &[&str] = &["annotation", "code", "link"];

/// Marks permitted together on a *styled* (non-monospace) text node,
/// transcribed from the `formatted_text_inline_node` variant.
const FORMATTED_INLINE_MARK_GROUP: &[&str] = &[
    "annotation",
    "backgroundColor",
    "em",
    "link",
    "strike",
    "strong",
    "subsup",
    "textColor",
    "underline",
];

/// The mutually-exclusive inline-mark groups. A text node's marks must all
/// fit within a *single* group — the upstream schema offers a text node as an
/// `anyOf` over these variants, so mixing marks from different groups (most
/// commonly `code` with any styling mark) is what the API rejects as opaque
/// `INVALID_INPUT`.
///
/// Note: `link` and `annotation` appear in both groups, so they never
/// conflict with anything. `code` appears only in the code group, which is
/// why it combines with nothing but `link`/`annotation`.
const INLINE_MARK_GROUPS: &[&[&str]] = &[CODE_INLINE_MARK_GROUP, FORMATTED_INLINE_MARK_GROUP];

/// True when some single group contains both marks (i.e. they may coexist on
/// one text node). Marks that belong to no group are treated as
/// non-conflicting here — their legality is decided by the allow-list check,
/// not the combination check.
fn marks_may_coexist(a: &str, b: &str) -> bool {
    let in_a_group = |m: &str| INLINE_MARK_GROUPS.iter().any(|g| g.contains(&m));
    if !in_a_group(a) || !in_a_group(b) {
        return true;
    }
    INLINE_MARK_GROUPS
        .iter()
        .any(|g| g.contains(&a) && g.contains(&b))
}

const INLINE_MARKS_ENTRIES: &[(&str, &[&str])] = &[
    // `caption` takes the same formatted and code text as a paragraph;
    // Confluence puts an inline comment's `annotation` there.
    ("caption", STD_INLINE_MARKS),
    ("codeBlock", CODE_BLOCK_INLINE_MARKS),
    ("decisionItem", STD_INLINE_MARKS),
    // `heading_node.content` is `inline_node`, the same as a paragraph's, so
    // heading text takes `code` too. Confluence and Jira both store it
    // (issue rust-works/jiraiya#119).
    ("heading", STD_INLINE_MARKS),
    ("paragraph", STD_INLINE_MARKS),
    ("taskItem", STD_INLINE_MARKS),
];

/// The marks each block node may carry, wherever it is. Sorted
/// alphabetically. A block with no entry is not checked.
///
/// Each was written to a Confluence page and a Jira issue and read back
/// (issue rust-works/jiraiya#181). Both kept `breakout` on a code block, an
/// expand and a layout section. Confluence dropped every other mark on these
/// blocks, `alignment` and `indentation` included, and for a list also
/// appended a junk
/// `__confluenceADFMigrationUnsupportedContentInternalExtension__` block to
/// the page; Jira refused each with an opaque 400 `INVALID_INPUT`.
/// [`BLOCK_MARKS_REFUSED_UNDER`] narrows these lists under some parents.
///
/// `breakout` on a `panel` or a `rule` departs from `full.json`, which gives
/// them no marks: the Confluence editor puts `breakout {mode: wide, width:
/// 760}` on every panel and divider it inserts, and Confluence keeps the mark
/// on a top-level panel (issue rust-works/jiraiya#484) and on a divider at the
/// top level, in a panel or in a bodied macro (issue rust-works/jiraiya#678),
/// so a page holding one must write back. Jira refuses either with a 400, as
/// it does a code block's `breakout` in a quote;
/// [`crate::atlassian::jira_marks`] refuses those before a Jira write.
const BLOCK_MARKS_ENTRIES: &[(&str, &[&str])] = &[
    ("blockquote", NO_BLOCK_MARKS),
    ("bulletList", NO_BLOCK_MARKS),
    ("codeBlock", BREAKOUT_BLOCK_MARKS),
    ("decisionList", NO_BLOCK_MARKS),
    ("expand", BREAKOUT_BLOCK_MARKS),
    ("heading", HEADING_BLOCK_MARKS),
    ("layoutSection", BREAKOUT_BLOCK_MARKS),
    ("nestedExpand", NO_BLOCK_MARKS),
    ("orderedList", NO_BLOCK_MARKS),
    ("panel", BREAKOUT_BLOCK_MARKS),
    ("paragraph", PARAGRAPH_BLOCK_MARKS),
    ("rule", BREAKOUT_BLOCK_MARKS),
    ("tableCell", TABLE_CELL_BLOCK_MARKS),
    ("tableHeader", TABLE_HEADER_BLOCK_MARKS),
    ("taskList", NO_BLOCK_MARKS),
];

/// Containers whose paragraphs and headings take no `alignment` or
/// `indentation` (`paragraph_with_no_marks_node` in `full.json`).
const UNALIGNED_PARENTS: &[&str] = &[
    "blockquote",
    "bodiedExtension",
    "expand",
    "listItem",
    "nestedExpand",
    "panel",
];

/// Containers whose code blocks take no `breakout`. A code block in a
/// `blockquote` or a `panel` is not one: Confluence stores the mark there,
/// though `full.json` allows it only at the top level.
const NO_CODE_BREAKOUT_PARENTS: &[&str] = &[
    "bodiedExtension",
    "expand",
    "layoutColumn",
    "listItem",
    "nestedExpand",
    "tableCell",
    "tableHeader",
];

/// Containers whose panels take no `breakout`: Confluence keeps the mark only
/// on a top-level panel and drops it in each of these (issue
/// rust-works/jiraiya#484).
const NO_PANEL_BREAKOUT_PARENTS: &[&str] = &[
    "bodiedExtension",
    "expand",
    "layoutColumn",
    "nestedExpand",
    "tableCell",
    "tableHeader",
];

/// Containers whose dividers take no `breakout`: Confluence drops it in each of
/// these, and keeps it at the top level, in a panel (wherever the panel is) and
/// in a bodied macro (issue rust-works/jiraiya#678).
const NO_RULE_BREAKOUT_PARENTS: &[&str] = &[
    "expand",
    "layoutColumn",
    "nestedExpand",
    "tableCell",
    "tableHeader",
];

/// `(node, parents, marks)`: marks that `node` takes elsewhere (see
/// [`BLOCK_MARKS_ENTRIES`]) but loses under any of `parents`.
///
/// Each was written to a Confluence page and a Jira issue and read back:
/// Confluence dropped the mark (a bodied macro holding an aligned paragraph
/// came back as a `legacy-content` extension) and Jira refused the document
/// with a 400 (issue rust-works/jiraiya#181, and rust-works/jiraiya#706 for
/// `fontSize` on a paragraph directly in a quote; a paragraph of a list item
/// in a quote keeps it). Jira refuses a panel's and a rule's `breakout`
/// everywhere, so their rows say where Confluence drops it. Parents that were
/// not probed are not listed, so they stay permissive.
const BLOCK_MARKS_REFUSED_UNDER: &[(&str, &[&str], &[&str])] = &[
    ("codeBlock", NO_CODE_BREAKOUT_PARENTS, &["breakout"]),
    ("expand", &["layoutColumn"], &["breakout"]),
    ("panel", NO_PANEL_BREAKOUT_PARENTS, &["breakout"]),
    ("rule", NO_RULE_BREAKOUT_PARENTS, &["breakout"]),
    ("heading", UNALIGNED_PARENTS, &["alignment", "indentation"]),
    (
        "paragraph",
        UNALIGNED_PARENTS,
        &["alignment", "indentation"],
    ),
    ("paragraph", &["tableCell", "tableHeader"], &["indentation"]),
    ("paragraph", &["blockquote"], &["fontSize"]),
];

/// Whether `node_type` loses `mark_type` under `parent_type`.
fn refused_under(node_type: &str, parent_type: &str, mark_type: &str) -> bool {
    BLOCK_MARKS_REFUSED_UNDER
        .iter()
        .any(|(node, parents, marks)| {
            *node == node_type && parents.contains(&parent_type) && marks.contains(&mark_type)
        })
}

static INLINE_MARKS: LazyLock<HashMap<&'static str, &'static [&'static str]>> =
    LazyLock::new(|| INLINE_MARKS_ENTRIES.iter().copied().collect());

static BLOCK_MARKS: LazyLock<HashMap<&'static str, &'static [&'static str]>> =
    LazyLock::new(|| BLOCK_MARKS_ENTRIES.iter().copied().collect());

/// Marks on an inline node that `full.json` gives no marks: an inline
/// comment, which Confluence accepts on any inline node.
const ANNOTATION_ONLY: &[&str] = &["annotation"];

/// The marks of `inlineExtension_with_marks_node`, and an inline comment.
const INLINE_EXTENSION_MARKS: &[&str] = &["annotation", "dataConsumer", "fragment"];

/// The marks of `mediaInline_node`.
const MEDIA_INLINE_MARKS: &[&str] = &["annotation", "border", "dataConsumer", "link"];

/// The marks each inline node other than `text` may carry, whatever its
/// parent. Sorted alphabetically.
///
/// Transcribed from the node definitions in `full.json`, where
/// `inlineExtension` and `mediaInline` list their own marks and the other
/// nodes list none, with one addition: every one of them takes an inline
/// comment's `annotation`. Confluence accepts it on any inline node and
/// stores it on a `date`, `emoji`, `inlineCard`, `mention` or `status`, and
/// a comment that spans a line break is read with the mark on the
/// `hardBreak`, so a page holding one must validate (Jira refuses the mark
/// on all of them). Both products refuse or drop every other mark on these
/// nodes (issue rust-works/jiraiya#141).
const INLINE_NODE_MARKS_ENTRIES: &[(&str, &[&str])] = &[
    ("date", ANNOTATION_ONLY),
    ("emoji", ANNOTATION_ONLY),
    ("hardBreak", ANNOTATION_ONLY),
    ("inlineCard", ANNOTATION_ONLY),
    ("inlineExtension", INLINE_EXTENSION_MARKS),
    ("mediaInline", MEDIA_INLINE_MARKS),
    ("mention", ANNOTATION_ONLY),
    ("placeholder", ANNOTATION_ONLY),
    ("status", ANNOTATION_ONLY),
];

static INLINE_NODE_MARKS: LazyLock<HashMap<&'static str, &'static [&'static str]>> =
    LazyLock::new(|| INLINE_NODE_MARKS_ENTRIES.iter().copied().collect());

/// Returns the allowed inline marks under an inline-content container, or
/// `None` if the container is not registered (permissive on unknown
/// parents).
#[must_use]
pub fn allowed_inline_marks(parent: &str) -> Option<&'static [&'static str]> {
    INLINE_MARKS.get(parent).copied()
}

/// Returns the allowed block-level marks for a block node type, or `None`
/// if the node has no registered block-mark allow-list.
#[must_use]
pub fn allowed_block_marks(node_type: &str) -> Option<&'static [&'static str]> {
    BLOCK_MARKS.get(node_type).copied()
}

/// Returns the marks an inline node other than `text` may carry, or `None`
/// for `text` (whose marks depend on its parent: see
/// [`allowed_inline_marks`]) and for any type that is not an inline node.
#[must_use]
pub fn allowed_inline_node_marks(node_type: &str) -> Option<&'static [&'static str]> {
    INLINE_NODE_MARKS.get(node_type).copied()
}

/// True when `node_type` is an inline node, whose marks are inline marks.
///
/// That is `text`, whose marks are checked against the parent's inline-mark
/// allow-list, or a node with its own list in [`allowed_inline_node_marks`].
/// Other nodes' marks are block marks.
#[must_use]
pub fn is_inline_node(node_type: &str) -> bool {
    node_type == "text" || INLINE_NODE_MARKS.contains_key(node_type)
}

/// True for the round-trip preservation wrapper. Accepted under any
/// context.
fn is_unsupported_mark(mark_type: &str) -> bool {
    mark_type == "unsupportedMark" || mark_type == "unsupportedNodeAttribute"
}

// -----------------------------------------------------------------------------
// Per-mark attribute schemas
// -----------------------------------------------------------------------------

const ENUM_SUBSUP_TYPE: &[&str] = &["sub", "sup"];
const ENUM_ALIGNMENT_ALIGN: &[&str] = &["start", "end", "center", "right", "left"];
const ENUM_BREAKOUT_MODE: &[&str] = &["wide", "full-width"];
const ENUM_FONT_SIZE: &[&str] = &["small"];

type MarkAttrEntry = (&'static str, AttrSchema);

const MARK_ATTR_ENTRIES: &[MarkAttrEntry] = &[
    // alignment — marks/alignment.ts
    (
        "alignment",
        AttrSchema {
            fields: &[(
                "align",
                AttrType::Enum(ENUM_ALIGNMENT_ALIGN),
                AttrPresence::Required,
            )],
        },
    ),
    // annotation — marks/annotation.ts
    (
        "annotation",
        AttrSchema {
            fields: &[
                ("id", AttrType::String, AttrPresence::Required),
                ("annotationType", AttrType::String, AttrPresence::Required),
            ],
        },
    ),
    // backgroundColor — marks/backgroundColor.ts
    // upstream: { color: ^#[0-9a-fA-F]{6}$ }. Confluence drops the mark for
    // a colour it cannot read and rewrites `red` or `#f00` as `#ff0000`; Jira
    // refuses every other form (issue rust-works/jiraiya#184). Both only ever
    // store `#rrggbb`.
    (
        "backgroundColor",
        AttrSchema {
            fields: &[("color", AttrType::HexColor, AttrPresence::Required)],
        },
    ),
    // border — marks/border.ts
    (
        "border",
        AttrSchema {
            fields: &[
                ("color", AttrType::String, AttrPresence::Required),
                ("size", AttrType::IntRange(1, 3), AttrPresence::Required),
            ],
        },
    ),
    // breakout — marks/breakout.ts
    (
        "breakout",
        AttrSchema {
            fields: &[(
                "mode",
                AttrType::Enum(ENUM_BREAKOUT_MODE),
                AttrPresence::Required,
            )],
        },
    ),
    // code — marks/code.ts (no attrs upstream)
    ("code", AttrSchema { fields: &[] }),
    // em — marks/em.ts (no attrs)
    ("em", AttrSchema { fields: &[] }),
    // fontSize — definitions/fontSize_mark
    (
        "fontSize",
        AttrSchema {
            fields: &[(
                "fontSize",
                AttrType::Enum(ENUM_FONT_SIZE),
                AttrPresence::Required,
            )],
        },
    ),
    // indentation — marks/indentation.ts
    (
        "indentation",
        AttrSchema {
            fields: &[("level", AttrType::IntRange(1, 6), AttrPresence::Required)],
        },
    ),
    // link — marks/link.ts
    // upstream: { href: string, title?: string, id?: string,
    //             collection?: string, occurrenceKey?: string }
    //
    // `href` is a plain string in `full.json` (`link_mark`), with no URI
    // format, and is checked as one. Confluence stores fragments
    // (`#Top-heading`), relative references (`../up.html`) and even hrefs
    // with spaces (`https://example.com/a b`) as sent, and Jira stores any
    // string, so an absolute-URL check rejects pages they return (issue
    // #118). Card URLs keep `AttrType::Url`.
    (
        "link",
        AttrSchema {
            fields: &[
                ("href", AttrType::String, AttrPresence::Required),
                ("title", AttrType::String, AttrPresence::Optional),
                ("id", AttrType::String, AttrPresence::Optional),
                ("collection", AttrType::String, AttrPresence::Optional),
                ("occurrenceKey", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // strike — marks/strike.ts (no attrs)
    ("strike", AttrSchema { fields: &[] }),
    // strong — marks/strong.ts (no attrs)
    ("strong", AttrSchema { fields: &[] }),
    // subsup — marks/subsup.ts
    (
        "subsup",
        AttrSchema {
            fields: &[(
                "type",
                AttrType::Enum(ENUM_SUBSUP_TYPE),
                AttrPresence::Required,
            )],
        },
    ),
    // textColor — marks/textColor.ts
    // upstream: { color: ^#[0-9a-fA-F]{6}$ }, as for backgroundColor.
    (
        "textColor",
        AttrSchema {
            fields: &[("color", AttrType::HexColor, AttrPresence::Required)],
        },
    ),
    // underline — marks/underline.ts (no attrs)
    ("underline", AttrSchema { fields: &[] }),
];

static MARK_ATTR_SCHEMAS: LazyLock<HashMap<&'static str, &'static AttrSchema>> =
    LazyLock::new(|| {
        MARK_ATTR_ENTRIES
            .iter()
            .map(|(mark_type, schema)| (*mark_type, schema))
            .collect()
    });

/// Returns the attribute schema for a mark type, or `None` if not
/// registered.
///
/// Permissive on unknown marks — they will still be flagged by the
/// allow-list check if they appear in a context that doesn't permit
/// them.
#[must_use]
pub fn mark_attr_schema(mark_type: &str) -> Option<&'static AttrSchema> {
    MARK_ATTR_SCHEMAS.get(mark_type).copied()
}

// -----------------------------------------------------------------------------
// Validation entry point
// -----------------------------------------------------------------------------

/// Validates the marks on a single node, appending any violations to `out`.
///
/// `parent_type` is the parent of `node`. `path` is the index path from
/// the document root to `node` (the same path used by the
/// `DisallowedChild` / `Arity` checks).
///
/// Mark validation is structured as:
///
/// 1. Determine the active allow-list:
///     - text node         → inline-marks for `parent_type`
///     - other inline node → its own marks, whatever the parent
///     - block node        → block-marks for `node.node_type`
///       Unknown contexts produce no allow-list and skip the check.
///
/// 2. For each mark on the node:
///     - If `mark_type` is `unsupported{Mark,NodeAttribute}`, accept it
///       (round-trip preservation wrapper).
///     - If the allow-list doesn't include the mark, emit
///       `DisallowedMark`.
///    - Validate the mark's `attrs` against `mark_attr_schema(mark_type)`,
///      emitting `InvalidMarkAttr` per problem.
pub fn validate_marks(
    parent_type: &str,
    node: &crate::atlassian::adf::AdfNode,
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    let Some(marks) = node.marks.as_ref() else {
        return;
    };
    if marks.is_empty() {
        return;
    }

    let node_type = node.node_type.as_str();
    let is_text = node_type == "text";
    let inline = is_inline_node(node_type);
    // The context that rejects a mark: the parent for text, otherwise the
    // node itself.
    let (allowed, context) = if is_text {
        (allowed_inline_marks(parent_type), parent_type)
    } else if inline {
        (allowed_inline_node_marks(node_type), node_type)
    } else {
        (allowed_block_marks(node_type), node_type)
    };

    // The marks this context takes, for the checks across marks.
    let mut allowed_here: Vec<&crate::atlassian::adf::AdfMark> = Vec::new();
    for (mark_idx, mark) in marks.iter().enumerate() {
        let mark_type = mark.mark_type.as_str();

        if is_unsupported_mark(mark_type) {
            continue;
        }

        if let Some(allowed) = allowed {
            if !allowed.contains(&mark_type) {
                out.push(AdfSchemaViolation::DisallowedMark {
                    mark_type: mark_type.to_string(),
                    parent_type: context.to_string(),
                    inline_index: inline.then(|| *path.last().unwrap_or(&0)),
                    path: path.to_vec(),
                });
                // Don't validate attrs for a mark that isn't even allowed
                // here — the schema lookup might still succeed but the
                // mark is structurally rejected.
                continue;
            }
        }
        if !inline && refused_under(node_type, parent_type, mark_type) {
            out.push(AdfSchemaViolation::DisallowedMark {
                mark_type: mark_type.to_string(),
                parent_type: format!("{node_type} inside {parent_type}"),
                inline_index: None,
                path: path.to_vec(),
            });
            continue;
        }
        allowed_here.push(mark);

        if let Some(schema) = mark_attr_schema(mark_type) {
            validate_mark_attrs_against(
                schema,
                mark_type,
                mark.attrs.as_ref(),
                mark_idx,
                path,
                out,
            );
        }
    }

    check_repeated_marks(context, &allowed_here, inline, path, out);

    // Cross-mark combination check (issue #1047). Only text marks are
    // partitioned into mutually-exclusive groups; the other inline nodes'
    // own lists and block marks have no such constraint.
    if is_text {
        check_inline_mark_combination(parent_type, marks, path, out);
    } else if matches!(node_type, "paragraph" | "heading") {
        check_block_mark_combination(node_type, &allowed_here, path, out);
    }
}

/// Whether `later` repeats `earlier` in a way that Confluence or Jira loses.
///
/// Inline comments overlap, so `annotation` may repeat, as may the round-trip
/// wrappers. Any other mark may repeat with the same attributes, which both
/// products store once, except `alignment` and `indentation`, which make
/// Confluence answer 500 however they are repeated. Two marks of one type that
/// differ are kept by neither: Confluence keeps the last `subsup`, `link` or
/// colour and Jira the first (issue rust-works/jiraiya#184).
fn repeats(
    earlier: &crate::atlassian::adf::AdfMark,
    later: &crate::atlassian::adf::AdfMark,
) -> bool {
    let mark_type = later.mark_type.as_str();
    earlier.mark_type == mark_type
        && mark_type != "annotation"
        && !is_unsupported_mark(mark_type)
        && (earlier.attrs != later.attrs || matches!(mark_type, "alignment" | "indentation"))
}

/// Emits a [`AdfSchemaViolation::RepeatedMark`] for the first mark in `marks`
/// that [`repeats`] an earlier one.
fn check_repeated_marks(
    context: &str,
    marks: &[&crate::atlassian::adf::AdfMark],
    inline: bool,
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    let repeated = marks
        .iter()
        .enumerate()
        .find(|(i, mark)| marks[..*i].iter().any(|earlier| repeats(earlier, mark)));
    if let Some((_, mark)) = repeated {
        out.push(AdfSchemaViolation::RepeatedMark {
            mark_type: mark.mark_type.clone(),
            parent_type: context.to_string(),
            inline_index: inline.then(|| *path.last().unwrap_or(&0)),
            path: path.to_vec(),
        });
    }
}

/// Emits a [`AdfSchemaViolation::ForbiddenMarkCombination`] for a block that
/// carries both `alignment` and `indentation`.
///
/// `full.json` gives a paragraph or heading one or the other
/// (`paragraph_with_alignment_node`, `paragraph_with_indentation_node`, ...).
/// Confluence answers both with a 500 and Jira with a 400 (issue
/// rust-works/jiraiya#181).
fn check_block_mark_combination(
    node_type: &str,
    marks: &[&crate::atlassian::adf::AdfMark],
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    let has = |mark_type: &str| marks.iter().any(|m| m.mark_type == mark_type);
    if has("alignment") && has("indentation") {
        out.push(AdfSchemaViolation::ForbiddenMarkCombination {
            mark_type: "alignment".to_string(),
            conflicts_with: "indentation".to_string(),
            parent_type: node_type.to_string(),
            inline_index: None,
            path: path.to_vec(),
        });
    }
}

/// Emits a single [`AdfSchemaViolation::ForbiddenMarkCombination`] for the
/// first pair of marks on `node` that cannot coexist on one text node per
/// [`INLINE_MARK_GROUPS`]. Reporting only the first pair keeps the diagnosis
/// focused (the same "surface the first violation" convention the rest of the
/// validator follows).
fn check_inline_mark_combination(
    parent_type: &str,
    marks: &[crate::atlassian::adf::AdfMark],
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    // Distinct mark types in first-seen order; skip the round-trip wrappers.
    let mut seen: Vec<&str> = Vec::new();
    for mark in marks {
        let m = mark.mark_type.as_str();
        if is_unsupported_mark(m) || seen.contains(&m) {
            continue;
        }
        seen.push(m);
    }

    for i in 0..seen.len() {
        for j in (i + 1)..seen.len() {
            if !marks_may_coexist(seen[i], seen[j]) {
                out.push(AdfSchemaViolation::ForbiddenMarkCombination {
                    mark_type: seen[i].to_string(),
                    conflicts_with: seen[j].to_string(),
                    parent_type: parent_type.to_string(),
                    inline_index: Some(*path.last().unwrap_or(&0)),
                    path: path.to_vec(),
                });
                return;
            }
        }
    }
}

fn validate_mark_attrs_against(
    schema: &AttrSchema,
    mark_type: &str,
    attrs: Option<&Value>,
    mark_idx: usize,
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    // Reuse the per-node validate_attrs by calling its underlying logic
    // through a small adapter that translates Missing/Invalid attr
    // violations into the mark-specific variants.
    let mut tmp: Vec<AdfSchemaViolation> = Vec::new();
    crate::atlassian::adf_attr_schema::validate_attrs(
        // The shared validate_attrs uses node_type as a *lookup key*. To
        // reuse its body without lookup, pass a sentinel that has no
        // schema and validate inline below. Easier: replicate the small
        // loop here so we control variant emission.
        "<__adf_mark_inline__>",
        attrs,
        path,
        &mut tmp,
    );
    debug_assert!(
        tmp.is_empty(),
        "sentinel must not match a registered schema"
    );

    // Inline replication of the schema walk so we emit the mark variants.
    let attr_obj = match attrs {
        Some(Value::Object(map)) => Some(map),
        Some(Value::Null) | None => None,
        Some(_other) => {
            for (field, _ty, presence) in schema.fields {
                if *presence == AttrPresence::Required {
                    out.push(AdfSchemaViolation::DisallowedMark {
                        mark_type: mark_type.to_string(),
                        parent_type: format!("<malformed attrs for mark '{mark_type}'>"),
                        inline_index: Some(mark_idx),
                        path: path.to_vec(),
                    });
                    let _ = field;
                    return;
                }
            }
            return;
        }
    };

    for (field, ty, presence) in schema.fields {
        let value = attr_obj.and_then(|m| m.get(*field));
        let value = match value {
            Some(Value::Null) | None => None,
            Some(v) => Some(v),
        };

        match (value, *presence) {
            (None, AttrPresence::Required) => {
                out.push(AdfSchemaViolation::InvalidMarkAttr {
                    mark_type: mark_type.to_string(),
                    attr_name: (*field).to_string(),
                    problem: crate::atlassian::adf_attr_schema::AttrProblem::WrongType {
                        expected: "present",
                    },
                    inline_index: Some(mark_idx),
                    path: path.to_vec(),
                });
            }
            (None, AttrPresence::Optional) => {}
            (Some(v), _) => {
                if let Some(problem) = crate::atlassian::adf_attr_schema::check_value(ty, v) {
                    out.push(AdfSchemaViolation::InvalidMarkAttr {
                        mark_type: mark_type.to_string(),
                        attr_name: (*field).to_string(),
                        problem,
                        inline_index: Some(mark_idx),
                        path: path.to_vec(),
                    });
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::needless_collect)]
mod tests {
    use super::*;
    use crate::atlassian::adf::{AdfMark, AdfNode};

    fn text_with_marks(text: &str, marks: Vec<AdfMark>) -> AdfNode {
        AdfNode {
            node_type: "text".to_string(),
            attrs: None,
            content: None,
            text: Some(text.to_string()),
            marks: Some(marks),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        }
    }

    fn paragraph_with_marks(marks: Vec<AdfMark>, content: Vec<AdfNode>) -> AdfNode {
        AdfNode {
            node_type: "paragraph".to_string(),
            attrs: None,
            content: if content.is_empty() {
                None
            } else {
                Some(content)
            },
            text: None,
            marks: Some(marks),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        }
    }

    fn mark(mark_type: &str, attrs: Option<serde_json::Value>) -> AdfMark {
        AdfMark {
            mark_type: mark_type.to_string(),
            attrs,
            extra: serde_json::Map::new(),
        }
    }

    fn run_inline(parent: &str, child: AdfNode) -> Vec<AdfSchemaViolation> {
        let mut out = Vec::new();
        validate_marks(parent, &child, &[0_usize], &mut out);
        out
    }

    fn run_block(node: AdfNode) -> Vec<AdfSchemaViolation> {
        let mut out = Vec::new();
        validate_marks("doc", &node, &[0_usize], &mut out);
        out
    }

    // ---- Inline marks: allow-list ---------------------------------------

    #[test]
    fn paragraph_allows_code_mark_on_text() {
        let node = text_with_marks("hi", vec![mark("code", None)]);
        assert!(run_inline("paragraph", node).is_empty());
    }

    #[test]
    fn heading_allows_code_mark_on_text() {
        // `heading_node.content` is `inline_node`, as a paragraph's is, and
        // Confluence and Jira both store `code` on heading text (issue rust-works/jiraiya#119).
        for marks in [
            vec![mark("code", None)],
            vec![
                mark("code", None),
                mark("link", Some(serde_json::json!({"href": "https://x.com"}))),
            ],
        ] {
            let node = text_with_marks("hi", marks);
            assert_eq!(run_inline("heading", node), vec![]);
        }
    }

    #[test]
    fn heading_text_keeps_the_mark_groups() {
        // `code` with a styling mark is still the forbidden combination.
        let node = text_with_marks("hi", vec![mark("code", None), mark("strong", None)]);
        let v = run_inline("heading", node);
        assert!(
            matches!(v.as_slice(), [AdfSchemaViolation::ForbiddenMarkCombination {
                mark_type, conflicts_with, parent_type, ..
            }] if mark_type == "code" && conflicts_with == "strong" && parent_type == "heading"),
            "got: {v:?}"
        );
    }

    #[test]
    fn code_block_rejects_any_mark_on_text() {
        let node = text_with_marks("hi", vec![mark("strong", None)]);
        let v = run_inline("codeBlock", node);
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn unknown_parent_skips_mark_validation() {
        let node = text_with_marks("hi", vec![mark("madeUp", None)]);
        assert!(run_inline("madeUpParent", node).is_empty());
    }

    #[test]
    fn unsupported_mark_accepted_anywhere() {
        let node = text_with_marks(
            "hi",
            vec![
                mark("unsupportedMark", None),
                mark("unsupportedNodeAttribute", None),
            ],
        );
        assert!(run_inline("heading", node).is_empty());
    }

    // ---- Block marks ----------------------------------------------------

    #[test]
    fn paragraph_block_allows_alignment() {
        let node = paragraph_with_marks(
            vec![mark(
                "alignment",
                Some(serde_json::json!({"align": "center"})),
            )],
            vec![AdfNode::text("x")],
        );
        assert!(run_block(node).is_empty());
    }

    #[test]
    fn paragraph_block_allows_a_small_font_size_only() {
        let sized = |size: &str| {
            paragraph_with_marks(
                vec![mark(
                    "fontSize",
                    Some(serde_json::json!({"fontSize": size})),
                )],
                vec![AdfNode::text("x")],
            )
        };
        assert!(run_block(sized("small")).is_empty());
        assert!(matches!(
            run_block(sized("huge")).as_slice(),
            [AdfSchemaViolation::InvalidMarkAttr { .. }]
        ));
    }

    /// Attributes that satisfy `mark_type`'s schema.
    fn valid_mark(mark_type: &str) -> AdfMark {
        let attrs = match mark_type {
            "annotation" => {
                Some(serde_json::json!({"id": "c-1", "annotationType": "inlineComment"}))
            }
            "border" => Some(serde_json::json!({"color": "#ff0000", "size": 1})),
            "dataConsumer" => Some(serde_json::json!({"sources": ["s"]})),
            "fragment" => Some(serde_json::json!({"localId": "f1", "name": "frag"})),
            "link" => Some(serde_json::json!({"href": "https://x.com"})),
            _ => None,
        };
        mark(mark_type, attrs)
    }

    /// An inline node of `node_type` carrying `marks`.
    fn inline_node(node_type: &str, marks: Vec<AdfMark>) -> AdfNode {
        let mut node = AdfNode::text("x");
        node.node_type = node_type.to_string();
        node.text = None;
        node.marks = Some(marks);
        node
    }

    #[test]
    fn inline_nodes_take_their_own_marks_under_any_parent() {
        // Issue rust-works/jiraiya#141: each inline node's marks are its own, not those of the
        // text around it.
        for (node_type, allowed) in INLINE_NODE_MARKS_ENTRIES {
            for mark_type in *allowed {
                for parent in ["paragraph", "heading", "taskItem", "madeUpParent"] {
                    let node = inline_node(node_type, vec![valid_mark(mark_type)]);
                    assert_eq!(
                        run_inline(parent, node),
                        vec![],
                        "{mark_type} on {node_type} under {parent}"
                    );
                }
            }
        }
    }

    #[test]
    fn inline_extension_takes_fragment_and_data_consumer_together() {
        let node = inline_node(
            "inlineExtension",
            vec![valid_mark("fragment"), valid_mark("dataConsumer")],
        );
        assert_eq!(run_inline("paragraph", node), vec![]);
    }

    #[test]
    fn inline_node_rejects_text_marks_naming_the_node() {
        // The node, not its parent, is what rejects the mark.
        for (node_type, mark_type) in [
            ("inlineExtension", "strong"),
            ("inlineExtension", "link"),
            ("mention", "strong"),
            ("mention", "link"),
            ("mention", "fragment"),
            ("emoji", "em"),
            ("date", "code"),
            ("status", "strike"),
            ("inlineCard", "link"),
            ("hardBreak", "strong"),
            ("hardBreak", "link"),
            ("placeholder", "em"),
            ("mediaInline", "strong"),
        ] {
            let node = inline_node(node_type, vec![valid_mark(mark_type)]);
            let v = run_inline("paragraph", node);
            assert!(
                matches!(v.as_slice(), [AdfSchemaViolation::DisallowedMark {
                    mark_type: m, parent_type, inline_index: Some(0), ..
                }] if m == mark_type && parent_type == node_type),
                "{mark_type} on {node_type}: {v:?}"
            );
            assert_eq!(
                v[0].to_string(),
                format!("ADF schema violation at /0: '{mark_type}' mark is not permitted on '{node_type}'")
            );
        }
    }

    #[test]
    fn inline_node_marks_skip_the_text_mark_groups() {
        // `annotation` and `link` are in both groups and `border` in neither,
        // but the combination check is for text only.
        let node = inline_node(
            "mediaInline",
            vec![
                valid_mark("border"),
                valid_mark("link"),
                valid_mark("annotation"),
                valid_mark("dataConsumer"),
            ],
        );
        assert_eq!(run_inline("paragraph", node), vec![]);
    }

    #[test]
    fn text_does_not_take_inline_node_marks() {
        for mark_type in ["border", "dataConsumer", "fragment"] {
            let node = text_with_marks("x", vec![valid_mark(mark_type)]);
            assert!(
                matches!(run_inline("paragraph", node).as_slice(),
                    [AdfSchemaViolation::DisallowedMark { parent_type, .. }] if parent_type == "paragraph"),
                "{mark_type}"
            );
        }
    }

    #[test]
    fn inline_node_lookups() {
        assert_eq!(allowed_inline_node_marks("text"), None);
        assert_eq!(allowed_inline_node_marks("paragraph"), None);
        assert_eq!(
            allowed_inline_node_marks("inlineExtension"),
            Some(INLINE_EXTENSION_MARKS)
        );
        assert!(is_inline_node("text"));
        assert!(is_inline_node("hardBreak"));
        assert!(!is_inline_node("paragraph"));
        assert!(!is_inline_node("madeUpInline"));
    }

    #[test]
    fn caption_text_takes_comments_and_code() {
        for (mark_type, attrs) in [
            (
                "annotation",
                Some(serde_json::json!({"id": "c-1", "annotationType": "inlineComment"})),
            ),
            ("code", None),
        ] {
            let node = text_with_marks("hi", vec![mark(mark_type, attrs)]);
            assert!(run_inline("caption", node).is_empty(), "{mark_type}");
        }
    }

    #[test]
    fn paragraph_block_rejects_border() {
        // border is a tableCell-only block mark.
        let node = paragraph_with_marks(
            vec![mark(
                "border",
                Some(serde_json::json!({"color": "#ff0000", "size": 1})),
            )],
            vec![AdfNode::text("x")],
        );
        let v = run_block(node);
        let disallowed: Vec<_> = v
            .iter()
            .filter(|v| matches!(v, AdfSchemaViolation::DisallowedMark { .. }))
            .collect();
        assert_eq!(disallowed.len(), 1, "got: {v:?}");
    }

    #[test]
    fn table_cell_allows_border() {
        let cell = AdfNode {
            node_type: "tableCell".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: Some(vec![mark(
                "border",
                Some(serde_json::json!({"color": "#ff0000", "size": 2})),
            )]),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        assert!(run_block(cell).is_empty());
    }

    // ---- Mark attr validation -------------------------------------------

    #[test]
    fn link_mark_with_valid_href_validates() {
        let node = text_with_marks(
            "hi",
            vec![mark(
                "link",
                Some(serde_json::json!({"href": "https://x.com"})),
            )],
        );
        assert!(run_inline("paragraph", node).is_empty());
    }

    #[test]
    fn link_mark_accepts_any_href_string_the_products_store() {
        // Confluence stores fragments, relative references and hrefs with
        // spaces as sent, and Jira stores any string (issue #118).
        for href in [
            "#Top-heading",
            "#",
            "/wiki/spaces/ENG/overview",
            "relative/path",
            "?q=1",
            "//example.com/x",
            "https://example.com/a b",
            "%zz",
            "",
            "mailto:someone@example.com",
        ] {
            let node = text_with_marks(
                "hi",
                vec![mark("link", Some(serde_json::json!({ "href": href })))],
            );
            let v = run_inline("paragraph", node);
            assert!(v.is_empty(), "href={href:?}: {v:?}");
        }
    }

    #[test]
    fn link_mark_with_non_string_href_flagged() {
        let node = text_with_marks(
            "hi",
            vec![mark("link", Some(serde_json::json!({"href": 42})))],
        );
        let v = run_inline("paragraph", node);
        assert!(
            matches!(v.as_slice(), [AdfSchemaViolation::InvalidMarkAttr {
                mark_type,
                attr_name,
                problem: crate::atlassian::adf_attr_schema::AttrProblem::WrongType {
                    expected: "string"
                },
                ..
            }] if mark_type == "link" && attr_name == "href"),
            "got: {v:?}"
        );
    }

    #[test]
    fn link_mark_missing_href_flagged() {
        let node = text_with_marks("hi", vec![mark("link", Some(serde_json::json!({})))]);
        let v = run_inline("paragraph", node);
        let invalid: Vec<_> = v
            .iter()
            .filter(|v| matches!(v, AdfSchemaViolation::InvalidMarkAttr { .. }))
            .collect();
        assert_eq!(invalid.len(), 1);
    }

    #[test]
    fn subsup_known_type_validates() {
        for t in ["sub", "sup"] {
            let node = text_with_marks(
                "hi",
                vec![mark("subsup", Some(serde_json::json!({"type": t})))],
            );
            assert!(run_inline("paragraph", node).is_empty());
        }
    }

    #[test]
    fn subsup_unknown_type_flagged() {
        let node = text_with_marks(
            "hi",
            vec![mark("subsup", Some(serde_json::json!({"type": "side"})))],
        );
        let v = run_inline("paragraph", node);
        let invalid: Vec<_> = v
            .iter()
            .filter(|v| matches!(v, AdfSchemaViolation::InvalidMarkAttr { .. }))
            .collect();
        assert_eq!(invalid.len(), 1);
    }

    #[test]
    fn indentation_level_in_range() {
        let node = paragraph_with_marks(
            vec![mark("indentation", Some(serde_json::json!({"level": 3})))],
            vec![AdfNode::text("x")],
        );
        assert!(run_block(node).is_empty());
    }

    #[test]
    fn indentation_level_out_of_range_flagged() {
        let node = paragraph_with_marks(
            vec![mark("indentation", Some(serde_json::json!({"level": 10})))],
            vec![AdfNode::text("x")],
        );
        let v = run_block(node);
        let invalid: Vec<_> = v
            .iter()
            .filter(|v| matches!(v, AdfSchemaViolation::InvalidMarkAttr { .. }))
            .collect();
        assert_eq!(invalid.len(), 1);
    }

    #[test]
    fn border_with_size_too_large_flagged() {
        let cell = AdfNode {
            node_type: "tableCell".to_string(),
            attrs: None,
            content: None,
            text: None,
            marks: Some(vec![mark(
                "border",
                Some(serde_json::json!({"color": "#ff0000", "size": 5})),
            )]),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        let v = run_block(cell);
        let invalid: Vec<_> = v
            .iter()
            .filter(|v| matches!(v, AdfSchemaViolation::InvalidMarkAttr { .. }))
            .collect();
        assert_eq!(invalid.len(), 1);
    }

    #[test]
    fn empty_marks_array_no_violations() {
        let node = text_with_marks("hi", vec![]);
        assert!(run_inline("paragraph", node).is_empty());
    }

    #[test]
    fn no_marks_field_no_violations() {
        let node = AdfNode::text("hi");
        assert!(run_inline("paragraph", node).is_empty());
    }

    // ── malformed attrs path on a mark ─────────────────────────────────

    #[test]
    fn link_mark_with_array_attrs_flagged_as_disallowed_mark() {
        // attrs is present but not an object (array). The link schema has
        // a required `href`, so the malformed-attrs branch fires and emits
        // a DisallowedMark with a sentinel parent_type marker.
        let node = text_with_marks(
            "click",
            vec![mark("link", Some(serde_json::json!([1, 2, 3])))],
        );
        let v = run_inline("paragraph", node);
        let disallowed: Vec<_> = v
            .iter()
            .filter(|v| matches!(v, AdfSchemaViolation::DisallowedMark { .. }))
            .collect();
        assert_eq!(disallowed.len(), 1, "got: {v:?}");
        match disallowed[0] {
            AdfSchemaViolation::DisallowedMark {
                mark_type,
                parent_type,
                ..
            } => {
                assert_eq!(mark_type, "link");
                assert!(
                    parent_type.contains("malformed attrs"),
                    "expected malformed-attrs sentinel, got: {parent_type}"
                );
            }
            other => panic!("expected DisallowedMark, got {other:?}"),
        }
    }

    #[test]
    fn code_mark_with_array_attrs_no_violation() {
        // `code` mark schema has no required fields, so the malformed-attrs
        // branch should fall through without emitting anything (covers the
        // bare `return;` arm at the bottom of the malformed-attrs match).
        let node = text_with_marks("x", vec![mark("code", Some(serde_json::json!([1, 2, 3])))]);
        assert!(run_inline("paragraph", node).is_empty());
    }

    // ── inline mark combinations (issue #1047) ────────────────────────

    fn combos(v: &[AdfSchemaViolation]) -> Vec<(&str, &str)> {
        v.iter()
            .filter_map(|x| match x {
                AdfSchemaViolation::ForbiddenMarkCombination {
                    mark_type,
                    conflicts_with,
                    ..
                } => Some((mark_type.as_str(), conflicts_with.as_str())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn strong_plus_code_is_forbidden() {
        // The issue's repeatable trigger: `**`text`**` → strong + code.
        let node = text_with_marks("hi", vec![mark("strong", None), mark("code", None)]);
        let v = run_inline("paragraph", node);
        assert_eq!(combos(&v), vec![("strong", "code")], "got: {v:?}");
    }

    #[test]
    fn code_plus_background_color_is_forbidden() {
        let node = text_with_marks(
            "hi",
            vec![
                mark("code", None),
                mark(
                    "backgroundColor",
                    Some(serde_json::json!({"color": "#ff0000"})),
                ),
            ],
        );
        let v = run_inline("paragraph", node);
        assert_eq!(combos(&v), vec![("code", "backgroundColor")], "got: {v:?}");
    }

    #[test]
    fn code_plus_link_is_allowed() {
        // `link` and `code` share the code-inline group, so a monospace link
        // is valid.
        let node = text_with_marks(
            "hi",
            vec![
                mark("code", None),
                mark("link", Some(serde_json::json!({"href": "https://x.com"}))),
            ],
        );
        let v = run_inline("paragraph", node);
        assert!(combos(&v).is_empty(), "got: {v:?}");
    }

    #[test]
    fn code_plus_annotation_is_allowed() {
        let node = text_with_marks(
            "hi",
            vec![
                mark("code", None),
                mark(
                    "annotation",
                    Some(serde_json::json!({"id": "a1", "annotationType": "inlineComment"})),
                ),
            ],
        );
        let v = run_inline("paragraph", node);
        assert!(combos(&v).is_empty(), "got: {v:?}");
    }

    #[test]
    fn styling_marks_combine_freely() {
        // strong + em + strike + underline all live in the formatted group.
        let node = text_with_marks(
            "hi",
            vec![
                mark("strong", None),
                mark("em", None),
                mark("strike", None),
                mark("underline", None),
            ],
        );
        let v = run_inline("paragraph", node);
        assert!(combos(&v).is_empty(), "got: {v:?}");
    }

    #[test]
    fn link_plus_text_color_is_allowed() {
        // Both live in the formatted group per the pinned upstream schema, so
        // this is NOT flagged (despite issue #1047's example listing it).
        let node = text_with_marks(
            "hi",
            vec![
                mark("link", Some(serde_json::json!({"href": "https://x.com"}))),
                mark("textColor", Some(serde_json::json!({"color": "#0000ff"}))),
            ],
        );
        let v = run_inline("paragraph", node);
        assert!(combos(&v).is_empty(), "got: {v:?}");
    }

    #[test]
    fn code_block_bold_code_flags_both_disallowed_and_combination() {
        // In a codeBlock, both marks are disallowed outright (DisallowedMark)
        // AND the bold+code pairing is a forbidden combination — so the
        // violation list mixes variants. `combos` must surface only the
        // combination, ignoring the DisallowedMarks.
        let node = text_with_marks("hi", vec![mark("strong", None), mark("code", None)]);
        let v = run_inline("codeBlock", node);
        assert!(
            v.iter()
                .any(|x| matches!(x, AdfSchemaViolation::DisallowedMark { .. })),
            "expected DisallowedMarks too, got: {v:?}"
        );
        assert_eq!(combos(&v), vec![("strong", "code")], "got: {v:?}");
    }

    #[test]
    fn only_first_conflicting_pair_is_reported() {
        // code conflicts with both strong and em; only the first pair fires.
        let node = text_with_marks(
            "hi",
            vec![mark("code", None), mark("strong", None), mark("em", None)],
        );
        let v = run_inline("paragraph", node);
        assert_eq!(combos(&v), vec![("code", "strong")], "got: {v:?}");
    }

    #[test]
    fn combination_check_records_parent_and_inline_index() {
        let node = text_with_marks("hi", vec![mark("code", None), mark("strong", None)]);
        let mut out = Vec::new();
        validate_marks("paragraph", &node, &[3_usize], &mut out);
        assert_eq!(out.len(), 1, "got: {out:?}");
        assert!(
            matches!(
                &out[0],
                AdfSchemaViolation::ForbiddenMarkCombination { parent_type, inline_index, path, .. }
                    if parent_type == "paragraph" && *inline_index == Some(3) && path.as_slice() == [3]
            ),
            "got: {out:?}"
        );
    }

    #[test]
    fn marks_may_coexist_treats_unknown_marks_as_non_conflicting() {
        // A mark outside every group is not flagged by the combination check
        // (its legality is the allow-list's job).
        assert!(marks_may_coexist("code", "madeUpMark"));
        assert!(marks_may_coexist("madeUpMark", "strong"));
    }

    // ── inline node under a parent without an inline-mark allow-list ──

    #[test]
    fn inline_node_under_unknown_parent_skips_mark_check() {
        // Parent has no inline-mark allow-list, so the mark is neither
        // accepted-by-allow-list nor flagged. Validates that the
        // `if let Some(allowed) = allowed { ... }` guard short-circuits
        // cleanly when `allowed` is `None`, but the per-mark attr schema
        // still runs (link.href validation here).
        let node = text_with_marks(
            "x",
            vec![mark("link", Some(serde_json::json!({"href": 42})))],
        );
        let v = run_inline("madeUpParent", node);
        // No DisallowedMark (no allow-list to violate).
        assert!(v
            .iter()
            .all(|v| !matches!(v, AdfSchemaViolation::DisallowedMark { .. })));
        // But the mark-attr validation still fires.
        assert!(v
            .iter()
            .any(|v| matches!(v, AdfSchemaViolation::InvalidMarkAttr { .. })));
    }

    // ---- Block marks by node and parent (issue rust-works/jiraiya#181) ----

    fn align() -> AdfMark {
        AdfMark::alignment("center")
    }

    fn indent() -> AdfMark {
        AdfMark::indentation(2)
    }

    fn breakout() -> AdfMark {
        AdfMark::breakout("wide", None)
    }

    /// A block of `node_type` carrying `marks`.
    fn block(node_type: &str, marks: Vec<AdfMark>) -> AdfNode {
        let mut node = paragraph_with_marks(marks, vec![]);
        node.node_type = node_type.to_string();
        node
    }

    /// The (mark, context) of each `DisallowedMark` in `violations`.
    fn disallowed(violations: &[AdfSchemaViolation]) -> Vec<(&str, &str)> {
        violations
            .iter()
            .filter_map(|v| match v {
                AdfSchemaViolation::DisallowedMark {
                    mark_type,
                    parent_type,
                    inline_index,
                    ..
                } => {
                    assert_eq!(*inline_index, None);
                    Some((mark_type.as_str(), parent_type.as_str()))
                }
                _ => None,
            })
            .collect()
    }

    fn run_block_under(parent: &str, node: AdfNode) -> Vec<AdfSchemaViolation> {
        let mut out = Vec::new();
        validate_marks(parent, &node, &[0_usize, 0], &mut out);
        out
    }

    #[test]
    fn lists_and_quotes_take_no_marks() {
        for node_type in [
            "blockquote",
            "bulletList",
            "decisionList",
            "nestedExpand",
            "orderedList",
            "taskList",
        ] {
            for m in [align(), indent(), breakout()] {
                let mark_type = m.mark_type.clone();
                let v = run_block(block(node_type, vec![m]));
                assert_eq!(
                    disallowed(&v),
                    vec![(mark_type.as_str(), node_type)],
                    "{mark_type} on {node_type}"
                );
            }
        }
    }

    #[test]
    fn wide_blocks_take_breakout_only() {
        for node_type in ["codeBlock", "expand", "layoutSection", "panel", "rule"] {
            assert!(run_block(block(node_type, vec![breakout()])).is_empty());
            for m in [align(), indent()] {
                let mark_type = m.mark_type.clone();
                let v = run_block(block(node_type, vec![m]));
                assert_eq!(disallowed(&v), vec![(mark_type.as_str(), node_type)]);
            }
        }
    }

    #[test]
    fn code_block_breakout_depends_on_the_parent() {
        // Confluence keeps it in a quote or a panel.
        for parent in ["doc", "blockquote", "panel"] {
            assert!(
                run_block_under(parent, block("codeBlock", vec![breakout()])).is_empty(),
                "{parent}"
            );
        }
        for parent in NO_CODE_BREAKOUT_PARENTS {
            let v = run_block_under(parent, block("codeBlock", vec![breakout()]));
            assert_eq!(
                disallowed(&v),
                vec![("breakout", format!("codeBlock inside {parent}").as_str())]
            );
        }
        let v = run_block_under("layoutColumn", block("expand", vec![breakout()]));
        assert_eq!(
            disallowed(&v),
            vec![("breakout", "expand inside layoutColumn")]
        );
    }

    #[test]
    fn panel_breakout_depends_on_the_parent() {
        // The Confluence editor stores this on every panel it inserts
        // (issue rust-works/jiraiya#484).
        let editor = AdfMark::breakout("wide", Some(760));
        let full_width = AdfMark::breakout("full-width", None);
        for m in [breakout(), editor.clone(), full_width] {
            assert!(run_block_under("doc", block("panel", vec![m])).is_empty());
        }
        for parent in NO_PANEL_BREAKOUT_PARENTS {
            let v = run_block_under(parent, block("panel", vec![editor.clone()]));
            assert_eq!(
                disallowed(&v),
                vec![("breakout", format!("panel inside {parent}").as_str())]
            );
        }
        for parent in ["bodiedSyncBlock", "futureContainer"] {
            assert!(run_block_under(parent, block("panel", vec![breakout()])).is_empty());
        }
    }

    #[test]
    fn rule_breakout_depends_on_the_parent() {
        // The Confluence editor stores this on a divider it inserts
        // (issue rust-works/jiraiya#678).
        let editor = AdfMark::breakout("wide", Some(760));
        let full_width = AdfMark::breakout("full-width", None);
        for parent in ["doc", "panel", "bodiedExtension", "bodiedSyncBlock"] {
            for m in [breakout(), editor.clone(), full_width.clone()] {
                assert!(
                    run_block_under(parent, block("rule", vec![m])).is_empty(),
                    "{parent}"
                );
            }
        }
        for parent in NO_RULE_BREAKOUT_PARENTS {
            let v = run_block_under(parent, block("rule", vec![editor.clone()]));
            assert_eq!(
                disallowed(&v),
                vec![("breakout", format!("rule inside {parent}").as_str())]
            );
        }
    }

    #[test]
    fn paragraph_and_heading_marks_depend_on_the_parent() {
        for parent in ["doc", "layoutColumn"] {
            for node_type in ["paragraph", "heading"] {
                for m in [align(), indent()] {
                    assert!(
                        run_block_under(parent, block(node_type, vec![m])).is_empty(),
                        "{node_type} in {parent}"
                    );
                }
            }
        }
        for parent in UNALIGNED_PARENTS {
            for node_type in ["paragraph", "heading"] {
                for m in [align(), indent()] {
                    let mark_type = m.mark_type.clone();
                    let v = run_block_under(parent, block(node_type, vec![m]));
                    let context = format!("{node_type} inside {parent}");
                    assert_eq!(disallowed(&v), vec![(mark_type.as_str(), context.as_str())]);
                }
            }
        }
        for parent in ["tableCell", "tableHeader"] {
            assert!(run_block_under(parent, block("paragraph", vec![align()])).is_empty());
            assert!(run_block_under(parent, block("heading", vec![indent()])).is_empty());
            let v = run_block_under(parent, block("paragraph", vec![indent()]));
            let context = format!("paragraph inside {parent}");
            assert_eq!(disallowed(&v), vec![("indentation", context.as_str())]);
        }
    }

    #[test]
    fn a_small_font_size_is_refused_on_a_paragraph_directly_in_a_quote() {
        let small = || mark("fontSize", Some(serde_json::json!({"fontSize": "small"})));
        for parent in [
            "doc",
            "bodiedExtension",
            "expand",
            "layoutColumn",
            "listItem",
            "nestedExpand",
            "panel",
            "tableCell",
            "tableHeader",
        ] {
            let v = run_block_under(parent, block("paragraph", vec![small()]));
            assert!(v.is_empty(), "{parent}: {v:?}");
        }
        let v = run_block_under("blockquote", block("paragraph", vec![small()]));
        assert_eq!(
            disallowed(&v),
            vec![("fontSize", "paragraph inside blockquote")]
        );

        // As JFM writes them: the attrs line inside the quote.
        use crate::atlassian::adf_validated::body_to_validated_adf;
        let refused = body_to_validated_adf("> small\n> {fontSize=small}\n").unwrap_err();
        assert!(
            format!("{refused:#}").contains("paragraph inside blockquote"),
            "{refused:#}"
        );
        body_to_validated_adf("> - small\n>   {fontSize=small}\n").unwrap();
    }

    #[test]
    fn unprobed_parents_stay_permissive() {
        for parent in ["bodiedSyncBlock", "futureContainer"] {
            assert!(run_block_under(parent, block("paragraph", vec![align()])).is_empty());
            assert!(run_block_under(parent, block("codeBlock", vec![breakout()])).is_empty());
        }
    }

    #[test]
    fn alignment_and_indentation_do_not_combine() {
        for node_type in ["paragraph", "heading"] {
            let v = run_block(block(node_type, vec![align(), indent()]));
            assert!(disallowed(&v).is_empty());
            assert_eq!(
                v,
                vec![AdfSchemaViolation::ForbiddenMarkCombination {
                    mark_type: "alignment".to_string(),
                    conflicts_with: "indentation".to_string(),
                    parent_type: node_type.to_string(),
                    inline_index: None,
                    path: vec![0],
                }]
            );
            assert!(v[0].to_string().contains(&format!("on one '{node_type}'")));
        }
    }

    // ---- Repeated marks (issue rust-works/jiraiya#184) -------------------

    #[test]
    fn a_repeated_text_mark_is_refused() {
        let node = text_with_marks(
            "x",
            vec![
                mark("subsup", Some(serde_json::json!({"type": "sub"}))),
                mark("subsup", Some(serde_json::json!({"type": "sup"}))),
            ],
        );
        let v = run_inline("paragraph", node);
        assert_eq!(
            v,
            vec![AdfSchemaViolation::RepeatedMark {
                mark_type: "subsup".to_string(),
                parent_type: "paragraph".to_string(),
                inline_index: Some(0),
                path: vec![0],
            }]
        );
        assert!(v[0]
            .to_string()
            .contains("more than once on one inline node"));
    }

    #[test]
    fn only_the_first_repeated_mark_is_reported() {
        let link = |href: &str| mark("link", Some(serde_json::json!({"href": href})));
        let colour = |c: &str| mark("textColor", Some(serde_json::json!({"color": c})));
        let node = text_with_marks(
            "x",
            vec![
                colour("#111111"),
                link("https://a.example/"),
                link("https://b.example/"),
                colour("#222222"),
            ],
        );
        let v = run_inline("paragraph", node);
        assert!(
            matches!(&v[..], [AdfSchemaViolation::RepeatedMark { mark_type, .. }] if mark_type == "link"),
            "{v:?}"
        );
    }

    #[test]
    fn an_identical_repeat_is_kept_once() {
        // Both products store it once.
        let colour = || mark("textColor", Some(serde_json::json!({"color": "#111111"})));
        let node = text_with_marks(
            "x",
            vec![mark("em", None), mark("em", None), colour(), colour()],
        );
        assert!(run_inline("paragraph", node).is_empty());
        assert!(run_block(block("codeBlock", vec![breakout(), breakout()])).is_empty());
        // Confluence answers two equal alignments or indentations with a 500.
        for m in [align(), indent()] {
            let mark_type = m.mark_type.clone();
            let v = run_block(block("paragraph", vec![m.clone(), m]));
            assert!(
                matches!(&v[..], [AdfSchemaViolation::RepeatedMark { mark_type: t, .. }] if *t == mark_type),
                "{v:?}"
            );
        }
    }

    #[test]
    fn refused_marks_are_not_also_reported_as_combined_or_repeated() {
        let v = run_block(block("bulletList", vec![align(), indent(), indent()]));
        assert_eq!(
            disallowed(&v),
            vec![
                ("alignment", "bulletList"),
                ("indentation", "bulletList"),
                ("indentation", "bulletList")
            ]
        );
        assert_eq!(v.len(), 3);
        let v = run_block_under("listItem", block("paragraph", vec![align(), indent()]));
        assert_eq!(v.len(), 2, "{v:?}");
    }

    #[test]
    fn a_repeated_block_mark_is_refused() {
        let v = run_block(block("paragraph", vec![align(), AdfMark::alignment("end")]));
        assert_eq!(
            v,
            vec![AdfSchemaViolation::RepeatedMark {
                mark_type: "alignment".to_string(),
                parent_type: "paragraph".to_string(),
                inline_index: None,
                path: vec![0],
            }]
        );
        assert!(v[0].to_string().contains("more than once on one block"));
    }

    #[test]
    fn annotations_and_wrappers_may_repeat() {
        let comment = |id: &str| {
            mark(
                "annotation",
                Some(serde_json::json!({"id": id, "annotationType": "inlineComment"})),
            )
        };
        let node = text_with_marks(
            "x",
            vec![
                comment("c-1"),
                comment("c-2"),
                mark("unsupportedMark", None),
                mark("unsupportedMark", None),
            ],
        );
        assert!(run_inline("paragraph", node).is_empty());
    }

    // ---- Colours (issue rust-works/jiraiya#184) ---------------------------

    #[test]
    fn colours_must_be_six_hex_digits() {
        for mark_type in ["textColor", "backgroundColor"] {
            for ok in ["#ff0000", "#FF00aa"] {
                let node = text_with_marks(
                    "x",
                    vec![mark(mark_type, Some(serde_json::json!({"color": ok})))],
                );
                assert!(run_inline("paragraph", node).is_empty(), "{ok}");
            }
            for bad in [
                "red",
                "#f00",
                "#ff00",
                "#ff000080",
                "ff0000",
                "rgb(255, 0, 0)",
                "",
            ] {
                let node = text_with_marks(
                    "x",
                    vec![mark(mark_type, Some(serde_json::json!({"color": bad})))],
                );
                let v = run_inline("paragraph", node);
                assert!(
                    matches!(
                        &v[..],
                        [AdfSchemaViolation::InvalidMarkAttr { attr_name, problem: crate::atlassian::adf_attr_schema::AttrProblem::BadFormat { reason }, .. }]
                            if attr_name == "color" && reason.contains("#rrggbb")
                    ),
                    "{mark_type} {bad:?}: {v:?}"
                );
            }
        }
    }
}
