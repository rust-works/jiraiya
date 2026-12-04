//! ADF per-node attribute schemas.
//!
//! Validates the `attrs` map on each ADF node against an upstream-derived
//! schema describing required/optional fields and their accepted shapes
//! (enum, integer range, URL, etc.).
//!
//! # Source of truth
//!
//! Attribute schemas are transcribed from
//! `packages/adf-schema/src/schema/nodes/<node>.ts` and
//! `packages/adf-schema/src/schema/marks/<mark>.ts` in the upstream
//! `@atlaskit/adf-schema` tarball pinned by
//! [`crate::atlassian::adf_schema::SCHEMA_VERSION`] /
//! [`crate::atlassian::adf_schema::UPSTREAM_TARBALL_SHA256`]. Each schema
//! entry cites the upstream file so refresh reviews are line-by-line
//! tractable.
//!
//! # Forward compatibility
//!
//! - Unknown node types are permissive (no validation runs). A future
//!   Atlassian schema addition does not start producing violations.
//! - Unknown attribute names are permissive (only declared fields are
//!   checked). This keeps round-trip safe — Atlassian sometimes adds
//!   optional fields that jiraiya's snapshot doesn't yet describe.
//! - `serde_json::Value::Null` for an optional field is treated as
//!   "absent" (matches Atlassian's payload conventions).
//!
//! # Coverage in this slice (PR #733-attrs)
//!
//! Schemas are encoded for the node types whose attribute mistakes are
//! user-visible and easy to produce by hand:
//!
//! - `panel.panelType`, `heading.level`, `media.type`, `mediaSingle.layout`,
//!   `taskItem.state`, `decisionItem.state`, `taskList.localId`,
//!   `decisionList.localId`, `status.color`, `extension.extensionType`,
//!   `extension.extensionKey`, `mention.id`, `date.timestamp`,
//!   `emoji.shortName`, `embedCard.url`, `expand.title`,
//!   `nestedExpand.title`, `orderedList.order`, `layoutColumn.width`,
//!   `codeBlock.language`, `bodiedExtension.extensionType`/`.extensionKey`,
//!   `multiBodiedExtension.extensionType`/`.extensionKey`/`.layout`.
//!
//! Mark-attribute schemas (`link.href`, `textColor.color`, …) live in the
//! mark-validation slice (PR #733-marks) and reuse the same `AttrType` /
//! `AttrProblem` machinery defined here.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::Value;

use crate::atlassian::adf::AdfNode;
use crate::atlassian::adf_schema::AdfSchemaViolation;

// -----------------------------------------------------------------------------
// Attribute-type primitives
// -----------------------------------------------------------------------------

/// Whether an attribute must be present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrPresence {
    /// The attribute must be present (and non-null).
    Required,
    /// The attribute may be present or absent. Null is treated as absent.
    Optional,
}

/// The accepted shape of an attribute value.
#[derive(Debug, Clone, PartialEq)]
pub enum AttrType {
    /// One of a finite list of string values, case-sensitive.
    Enum(&'static [&'static str]),
    /// A named status color or exactly six ASCII hex digits prefixed with `#`.
    StatusColor,
    /// An integer (no fractional part) in `[lo, hi]` inclusive.
    IntRange(i64, i64),
    /// A number in `[lo, hi]` inclusive (accepts integers).
    NumRange(f64, f64),
    /// A number whose accepted `[lo, hi]` range depends on a sibling
    /// attribute's value.
    ///
    /// When the sibling attribute named `sibling` equals the string `equals`,
    /// the value is checked against `when_true`; otherwise (sibling absent,
    /// non-string, or a different string) against `when_false`.
    ///
    /// Models the upstream `mediaSingle.width` `anyOf`: pixel widths
    /// (`widthType = "pixel"`) are unbounded, percentage widths (the default)
    /// cap at 100. Resolution requires the full attr map, so it happens in
    /// [`validate_attrs`] before [`check_value`] runs.
    CondNumRange {
        /// Name of the sibling attribute that selects the range.
        sibling: &'static str,
        /// Sibling string value that selects [`Self::CondNumRange::when_true`].
        equals: &'static str,
        /// Inclusive `(lo, hi)` used when the sibling equals `equals`.
        when_true: (f64, f64),
        /// Inclusive `(lo, hi)` used otherwise.
        when_false: (f64, f64),
    },
    /// A boolean.
    Bool,
    /// Any JSON string (no further validation).
    String,
    /// A JSON string that is not empty.
    NonEmptyString,
    /// A colour written `#` and six hex digits, in either case (the
    /// `^#[0-9a-fA-F]{6}$` pattern of `textColor_mark` and
    /// `backgroundColor_mark`).
    HexColor,
    /// A string that parses as an absolute URL.
    Url,
    /// A JSON object (any shape).
    Object,
    /// Any JSON value. Used for fields whose shape we have not audited.
    Free,
}

/// What is wrong with an attribute value, surfaced inside
/// [`AdfSchemaViolation::InvalidAttr`].
#[derive(Debug, Clone, PartialEq)]
pub enum AttrProblem {
    /// The value is a string but not in the allowed enum.
    NotInEnum {
        /// The accepted values, in declaration order.
        allowed: Vec<&'static str>,
        /// The actual value supplied (rendered as a string for display).
        actual: String,
    },
    /// The value is an integer outside the accepted range.
    OutOfRange {
        /// Inclusive lower bound.
        lo: i64,
        /// Inclusive upper bound.
        hi: i64,
        /// The actual value supplied.
        actual: i64,
    },
    /// The value is a number outside the accepted range.
    OutOfRangeF {
        /// Inclusive lower bound.
        lo: f64,
        /// Inclusive upper bound.
        hi: f64,
        /// The actual value supplied.
        actual: f64,
    },
    /// The value's JSON kind is wrong.
    WrongType {
        /// What was expected (e.g. `"string"`, `"integer"`, `"object"`).
        expected: &'static str,
    },
    /// The value is a string but doesn't satisfy a structured constraint.
    BadFormat {
        /// Short reason (e.g. `"not a valid URL"`).
        reason: &'static str,
    },
}

impl std::fmt::Display for AttrProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInEnum { allowed, actual } => {
                let allowed_str = allowed
                    .iter()
                    .map(|a| format!("'{a}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "value '{actual}' is not in the allowed set ({allowed_str})"
                )
            }
            Self::OutOfRange { lo, hi, actual } => {
                write!(
                    f,
                    "value {actual} is outside the allowed range [{lo}, {hi}]"
                )
            }
            Self::OutOfRangeF { lo, hi, actual } => {
                write!(
                    f,
                    "value {actual} is outside the allowed range [{lo}, {hi}]"
                )
            }
            Self::WrongType { expected } => {
                write!(f, "value has wrong type (expected {expected})")
            }
            Self::BadFormat { reason } => write!(f, "{reason}"),
        }
    }
}

/// Schema describing the legal `attrs` for one node (or mark) type.
#[derive(Debug, Clone)]
pub struct AttrSchema {
    /// Field name → (type, presence). Order is preserved for diff stability
    /// against the upstream source.
    pub fields: &'static [(&'static str, AttrType, AttrPresence)],
}

// -----------------------------------------------------------------------------
// Per-node attribute schemas
// -----------------------------------------------------------------------------

const ENUM_PANEL_TYPE: &[&str] = &[
    "info", "note", "tip", "warning", "success", "error", "custom",
];

const ENUM_TASK_STATE: &[&str] = &["TODO", "DONE"];

const ENUM_DECISION_STATE: &[&str] = &["DECIDED", "UNDECIDED"];

const ENUM_MEDIA_TYPE: &[&str] = &["file", "link", "external"];

const ENUM_MEDIA_SINGLE_LAYOUT: &[&str] = &[
    "align-end",
    "align-start",
    "center",
    "full-width",
    "wide",
    "wrap-left",
    "wrap-right",
];

const ENUM_STATUS_COLOR: &[&str] = &["neutral", "purple", "blue", "red", "yellow", "green"];

const ENUM_MENTION_USER_TYPE: &[&str] = &["DEFAULT", "SPECIAL", "APP", "TEAM"];

const ENUM_EXTENSION_LAYOUT: &[&str] = &["default", "wide", "full-width"];

/// The layouts of `blockCard` and `embedCard`.
const ENUM_CARD_LAYOUT: &[&str] = &[
    "align-end",
    "align-start",
    "center",
    "full-width",
    "wide",
    "wrap-left",
    "wrap-right",
];

// Per-node entries. Each entry cites the upstream source file. Sorted
// alphabetically by node type for diffability.
type AttrEntry = (&'static str, AttrSchema);

const ATTR_ENTRIES: &[AttrEntry] = &[
    // blockCard — definitions/blockCard_node
    // upstream: { url } | { data } | { datasource, url?, layout?, width? }
    // Each is optional here; [`validate_card_source`] requires one of `url`,
    // `data` and `datasource`.
    (
        "blockCard",
        AttrSchema {
            fields: &[
                ("url", AttrType::Url, AttrPresence::Optional),
                ("data", AttrType::Object, AttrPresence::Optional),
                ("datasource", AttrType::Object, AttrPresence::Optional),
                (
                    "layout",
                    AttrType::Enum(ENUM_CARD_LAYOUT),
                    AttrPresence::Optional,
                ),
                (
                    "width",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
            ],
        },
    ),
    // bodiedExtension — definitions/bodiedExtension_node
    (
        "bodiedExtension",
        AttrSchema {
            fields: &[
                ("extensionType", AttrType::String, AttrPresence::Required),
                ("extensionKey", AttrType::String, AttrPresence::Required),
                (
                    "layout",
                    AttrType::Enum(ENUM_EXTENSION_LAYOUT),
                    AttrPresence::Optional,
                ),
                ("parameters", AttrType::Object, AttrPresence::Optional),
                ("text", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // codeBlock — definitions/codeBlock_node
    // upstream: { language?: string }
    (
        "codeBlock",
        AttrSchema {
            fields: &[("language", AttrType::String, AttrPresence::Optional)],
        },
    ),
    // date — definitions/date_node
    // upstream: { timestamp: string, minLength 1 } (epoch-ms as a string,
    // e.g. "1690000000000"). Confluence drops a date with an empty timestamp
    // and Jira refuses it (issue rust-works/jiraiya#184). Only Confluence
    // needs the digits: Jira stores any other string, so
    // `confluence_links::check_dates` checks them.
    (
        "date",
        AttrSchema {
            fields: &[(
                "timestamp",
                AttrType::NonEmptyString,
                AttrPresence::Required,
            )],
        },
    ),
    // decisionItem — definitions/decisionItem_node
    // upstream requires `localId`; see `taskItem` for why it is optional here.
    (
        "decisionItem",
        AttrSchema {
            fields: &[
                ("localId", AttrType::String, AttrPresence::Optional),
                (
                    "state",
                    AttrType::Enum(ENUM_DECISION_STATE),
                    AttrPresence::Required,
                ),
            ],
        },
    ),
    // decisionList — definitions/decisionList_node
    // upstream requires `localId`; see `taskItem` for why it is optional here.
    (
        "decisionList",
        AttrSchema {
            fields: &[("localId", AttrType::String, AttrPresence::Optional)],
        },
    ),
    // embedCard — definitions/embedCard_node
    (
        "embedCard",
        AttrSchema {
            fields: &[
                ("url", AttrType::Url, AttrPresence::Required),
                (
                    "layout",
                    AttrType::Enum(ENUM_CARD_LAYOUT),
                    AttrPresence::Required,
                ),
                (
                    "width",
                    AttrType::NumRange(0.0, 100.0),
                    AttrPresence::Optional,
                ),
                (
                    "originalHeight",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
                (
                    "originalWidth",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
            ],
        },
    ),
    // emoji — definitions/emoji_node
    (
        "emoji",
        AttrSchema {
            fields: &[
                ("shortName", AttrType::String, AttrPresence::Required),
                ("id", AttrType::String, AttrPresence::Optional),
                ("text", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // expand — definitions/expand_node
    (
        "expand",
        AttrSchema {
            fields: &[("title", AttrType::String, AttrPresence::Optional)],
        },
    ),
    // extension — definitions/extension_node
    (
        "extension",
        AttrSchema {
            fields: &[
                ("extensionType", AttrType::String, AttrPresence::Required),
                ("extensionKey", AttrType::String, AttrPresence::Required),
                (
                    "layout",
                    AttrType::Enum(ENUM_EXTENSION_LAYOUT),
                    AttrPresence::Optional,
                ),
                ("parameters", AttrType::Object, AttrPresence::Optional),
                ("text", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // heading — definitions/heading_node
    // upstream: { level: 1..=6 }
    (
        "heading",
        AttrSchema {
            fields: &[("level", AttrType::IntRange(1, 6), AttrPresence::Required)],
        },
    ),
    // inlineCard — definitions/inlineCard_node
    (
        "inlineCard",
        AttrSchema {
            fields: &[
                ("url", AttrType::Url, AttrPresence::Optional),
                ("data", AttrType::Object, AttrPresence::Optional),
            ],
        },
    ),
    // inlineExtension — definitions/inlineExtension_node
    (
        "inlineExtension",
        AttrSchema {
            fields: &[
                ("extensionType", AttrType::String, AttrPresence::Required),
                ("extensionKey", AttrType::String, AttrPresence::Required),
                ("parameters", AttrType::Object, AttrPresence::Optional),
                ("text", AttrType::String, AttrPresence::Optional),
                ("localId", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // layoutColumn — definitions/layoutColumn_node
    // upstream: { width: number 0..=100 }
    (
        "layoutColumn",
        AttrSchema {
            fields: &[(
                "width",
                AttrType::NumRange(0.0, 100.0),
                AttrPresence::Required,
            )],
        },
    ),
    // media — definitions/media_node
    // A `file` or `link` media also needs `id` and `collection`; see
    // [`validate_media_ids`].
    (
        "media",
        AttrSchema {
            fields: &[
                (
                    "type",
                    AttrType::Enum(ENUM_MEDIA_TYPE),
                    AttrPresence::Required,
                ),
                ("id", AttrType::NonEmptyString, AttrPresence::Optional),
                ("collection", AttrType::String, AttrPresence::Optional),
                ("url", AttrType::String, AttrPresence::Optional),
                ("alt", AttrType::String, AttrPresence::Optional),
                (
                    "width",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
                (
                    "height",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
                ("occurrenceKey", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // mediaSingle — definitions/mediaSingle_node
    // upstream `attrs` is an `anyOf`: width ∈ [0, 100] for the percentage
    // branch (the default when widthType is absent), width ∈ [0, ∞) for the
    // pixel branch (widthType = "pixel"). Real Confluence emits pixel widths
    // well above 100 for editor-sized images, so the range must branch on
    // widthType rather than cap unconditionally (issue #1037).
    (
        "mediaSingle",
        AttrSchema {
            fields: &[
                (
                    "layout",
                    AttrType::Enum(ENUM_MEDIA_SINGLE_LAYOUT),
                    AttrPresence::Optional,
                ),
                (
                    "width",
                    AttrType::CondNumRange {
                        sibling: "widthType",
                        equals: "pixel",
                        when_true: (0.0, f64::MAX),
                        when_false: (0.0, 100.0),
                    },
                    AttrPresence::Optional,
                ),
                ("widthType", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // mediaInline — definitions/mediaInline_node
    // upstream: { type?, id (minLength 1), collection, ... }. `id` and
    // `collection` are optional here because an `external` one has neither;
    // [`validate_media_ids`] requires them on the others.
    (
        "mediaInline",
        AttrSchema {
            fields: &[
                ("id", AttrType::NonEmptyString, AttrPresence::Optional),
                ("collection", AttrType::String, AttrPresence::Optional),
                ("alt", AttrType::String, AttrPresence::Optional),
                ("occurrenceKey", AttrType::String, AttrPresence::Optional),
                (
                    "width",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
                (
                    "height",
                    AttrType::NumRange(0.0, f64::MAX),
                    AttrPresence::Optional,
                ),
            ],
        },
    ),
    // mention — definitions/mention_node
    // An empty `id` is not refused by either product, but Confluence stores
    // the mention as `@Unlicensed user` and Jira as `@unknown` (issue
    // rust-works/jiraiya#184).
    (
        "mention",
        AttrSchema {
            fields: &[
                ("id", AttrType::NonEmptyString, AttrPresence::Required),
                ("text", AttrType::String, AttrPresence::Optional),
                (
                    "userType",
                    AttrType::Enum(ENUM_MENTION_USER_TYPE),
                    AttrPresence::Optional,
                ),
                ("accessLevel", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // multiBodiedExtension — definitions/multiBodiedExtension_node in
    // stage-0.json (full.json does not have it; see
    // `adf_schema::STAGE0_ENTRIES`)
    // upstream: { extensionKey, extensionType, parameters?, text?, layout?,
    //             localId? }
    (
        "multiBodiedExtension",
        AttrSchema {
            fields: &[
                ("extensionType", AttrType::String, AttrPresence::Required),
                ("extensionKey", AttrType::String, AttrPresence::Required),
                (
                    "layout",
                    AttrType::Enum(ENUM_EXTENSION_LAYOUT),
                    AttrPresence::Optional,
                ),
                ("parameters", AttrType::Object, AttrPresence::Optional),
                ("text", AttrType::String, AttrPresence::Optional),
                ("localId", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // nestedExpand — definitions/nestedExpand_node
    (
        "nestedExpand",
        AttrSchema {
            fields: &[("title", AttrType::String, AttrPresence::Optional)],
        },
    ),
    // orderedList — definitions/orderedList_node
    // upstream: { order?: positive integer }
    (
        "orderedList",
        AttrSchema {
            fields: &[(
                "order",
                AttrType::IntRange(0, i64::MAX),
                AttrPresence::Optional,
            )],
        },
    ),
    // panel — definitions/panel_node
    // upstream: { panelType: enum }
    (
        "panel",
        AttrSchema {
            fields: &[(
                "panelType",
                AttrType::Enum(ENUM_PANEL_TYPE),
                AttrPresence::Required,
            )],
        },
    ),
    // status — definitions/status_node
    (
        "status",
        AttrSchema {
            fields: &[
                ("text", AttrType::String, AttrPresence::Required),
                ("color", AttrType::StatusColor, AttrPresence::Required),
                ("localId", AttrType::String, AttrPresence::Optional),
                ("style", AttrType::String, AttrPresence::Optional),
            ],
        },
    ),
    // taskItem — definitions/taskItem_node
    // upstream requires `localId`, but Confluence stores a task written in
    // storage format without a task id as `"localId": null` and returns it so
    // (issue rust-works/jiraiya#312). Confluence accepts a task or decision
    // list or item whose `localId` is missing or null, and assigns one; Jira
    // refuses it, so `ValidatedAdfDocument` fills in `""`, which both accept.
    (
        "taskItem",
        AttrSchema {
            fields: &[
                ("localId", AttrType::String, AttrPresence::Optional),
                (
                    "state",
                    AttrType::Enum(ENUM_TASK_STATE),
                    AttrPresence::Required,
                ),
            ],
        },
    ),
    // taskList — definitions/taskList_node
    // upstream requires `localId`; see `taskItem` for why it is optional here.
    (
        "taskList",
        AttrSchema {
            fields: &[("localId", AttrType::String, AttrPresence::Optional)],
        },
    ),
];

static ATTR_SCHEMAS: LazyLock<HashMap<&'static str, &'static AttrSchema>> = LazyLock::new(|| {
    ATTR_ENTRIES
        .iter()
        .map(|(node_type, schema)| (*node_type, schema))
        .collect()
});

/// Returns the attribute schema for a node type, or `None` if not registered.
#[must_use]
pub fn attr_schema(node_type: &str) -> Option<&'static AttrSchema> {
    ATTR_SCHEMAS.get(node_type).copied()
}

// -----------------------------------------------------------------------------
// Attribute validation
// -----------------------------------------------------------------------------

/// Validates what a node has beside its `attrs`.
///
/// A `text` node needs its `text` (see
/// [`AdfSchemaViolation::MissingText`]). An expand takes no top-level
/// `parameters`: the pinned schema allows no such field, and Confluence and
/// JIRA refuse the whole document.
pub fn validate_node_fields(node: &AdfNode, path: &[usize], out: &mut Vec<AdfSchemaViolation>) {
    if node.node_type == "text" && node.text.is_none() {
        out.push(AdfSchemaViolation::MissingText {
            path: path.to_vec(),
        });
    }
    let expand = matches!(node.node_type.as_str(), "expand" | "nestedExpand");
    if expand && node.parameters.is_some() {
        out.push(AdfSchemaViolation::InvalidAttr {
            node_type: node.node_type.clone(),
            attr_name: "parameters".to_string(),
            problem: AttrProblem::BadFormat {
                reason: "Confluence and JIRA refuse `parameters` on an expand",
            },
            path: path.to_vec(),
        });
    }
}

/// Validates `attrs` against the schema for `node_type`, appending any
/// violations to `out`.
///
/// `path` should be the index path from the document root to the node whose
/// attrs are being validated. Each emitted violation will carry that path.
///
/// If `node_type` has no registered schema, no violations are emitted (the
/// validator is permissive on unknown node types). If the schema declares
/// fields but `attrs` is `None` and there are no required fields, no
/// violations are emitted either.
pub fn validate_attrs(
    node_type: &str,
    attrs: Option<&Value>,
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    let Some(schema) = attr_schema(node_type) else {
        return;
    };
    validate_card_source(node_type, attrs, path, out);
    validate_media_ids(node_type, attrs, path, out);

    // Treat `Some(Null)` and missing object both as "absent".
    let attr_obj = match attrs {
        Some(Value::Object(map)) => Some(map),
        Some(Value::Null) | None => None,
        Some(_other) => {
            // attrs is present but not an object — every required field is
            // effectively missing; flag the most common failure (any field of
            // wrong shape) by reporting one MissingAttr per required field.
            // This mirrors how Atlassian's renderer treats malformed attrs.
            for (field, _ty, presence) in schema.fields {
                if *presence == AttrPresence::Required {
                    out.push(AdfSchemaViolation::MissingAttr {
                        node_type: node_type.to_string(),
                        attr_name: (*field).to_string(),
                        path: path.to_vec(),
                    });
                }
            }
            return;
        }
    };

    for (field, ty, presence) in schema.fields {
        let value = attr_obj.and_then(|m| m.get(*field));

        // Treat explicit Null as absent.
        let value = match value {
            Some(Value::Null) | None => None,
            Some(v) => Some(v),
        };

        match (value, *presence) {
            (None, AttrPresence::Required) => {
                out.push(AdfSchemaViolation::MissingAttr {
                    node_type: node_type.to_string(),
                    attr_name: (*field).to_string(),
                    path: path.to_vec(),
                });
            }
            (None, AttrPresence::Optional) => {
                // Absent and optional — fine.
            }
            (Some(v), _) => {
                // Resolve sibling-conditional types (e.g. mediaSingle.width
                // depends on widthType) against the full attr map before
                // shape-checking; non-conditional types pass through unchanged.
                let effective = resolve_attr_type(ty, attr_obj);
                if let Some(problem) = check_value(&effective, v) {
                    out.push(AdfSchemaViolation::InvalidAttr {
                        node_type: node_type.to_string(),
                        attr_name: (*field).to_string(),
                        problem,
                        path: path.to_vec(),
                    });
                }
            }
        }
    }
}

/// Reports a smart link card with nothing to show: `blockCard` needs one of
/// `url`, `data` and `datasource`, `inlineCard` one of `url` and `data`, and a
/// `datasource` needs its `id`, `parameters` and `views`.
fn validate_card_source(
    node_type: &str,
    attrs: Option<&Value>,
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    let sources: &[&str] = match node_type {
        "blockCard" => &["url", "data", "datasource"],
        "inlineCard" => &["url", "data"],
        _ => return,
    };
    let present = |value: Option<&Value>| value.is_some_and(|v| !v.is_null());
    let mut missing = |attr_name: &str| {
        out.push(AdfSchemaViolation::MissingAttr {
            node_type: node_type.to_string(),
            attr_name: attr_name.to_string(),
            path: path.to_vec(),
        });
    };
    if !sources
        .iter()
        .any(|key| present(attrs.and_then(|a| a.get(key))))
    {
        missing("url");
    }
    if let Some(datasource @ Value::Object(_)) = attrs.and_then(|a| a.get("datasource")) {
        for (key, name) in [
            ("id", "datasource.id"),
            ("parameters", "datasource.parameters"),
            ("views", "datasource.views"),
        ] {
            if !present(datasource.get(key)) {
                missing(name);
            }
        }
    }
}

/// Whether a node of `node_type`, with the `type` attribute `media_type`, is
/// media that names a stored file: a `media` of type `file` or `link`, or a
/// `mediaInline` of any type but `external`.
pub(crate) fn media_names_a_file(node_type: &str, media_type: Option<&str>) -> bool {
    match node_type {
        "media" => matches!(media_type, Some("file" | "link")),
        "mediaInline" => media_type != Some("external"),
        _ => false,
    }
}

/// Reports a `media` of type `file` or `link`, or a `mediaInline` of any type
/// but `external`, without the `id` and `collection` that name its file.
///
/// Confluence stores such a node as `id=UNKNOWN_MEDIA_ID`, or refuses a `link`
/// one with a 400, and Jira refuses each (issue rust-works/jiraiya#184). Both
/// return `collection`, empty in Jira, on every file they store, so a node
/// read from either always has it.
fn validate_media_ids(
    node_type: &str,
    attrs: Option<&Value>,
    path: &[usize],
    out: &mut Vec<AdfSchemaViolation>,
) {
    let media_type = attrs.and_then(|a| a.get("type")).and_then(Value::as_str);
    if !media_names_a_file(node_type, media_type) {
        return;
    }
    for attr_name in ["id", "collection"] {
        if attrs
            .and_then(|a| a.get(attr_name))
            .is_none_or(Value::is_null)
        {
            out.push(AdfSchemaViolation::MissingAttr {
                node_type: node_type.to_string(),
                attr_name: attr_name.to_string(),
                path: path.to_vec(),
            });
        }
    }
}

/// Resolves a possibly sibling-conditional [`AttrType`] into a concrete one,
/// using the node's full attribute map to pick the branch.
///
/// [`AttrType::CondNumRange`] collapses to a plain [`AttrType::NumRange`]
/// chosen by the sibling attribute; every other type is returned unchanged
/// (a cheap clone — all variants hold only `Copy` data or `&'static` slices).
fn resolve_attr_type(ty: &AttrType, attrs: Option<&serde_json::Map<String, Value>>) -> AttrType {
    match ty {
        AttrType::CondNumRange {
            sibling,
            equals,
            when_true,
            when_false,
        } => {
            let selected =
                attrs.and_then(|m| m.get(*sibling)).and_then(Value::as_str) == Some(*equals);
            let (lo, hi) = if selected { *when_true } else { *when_false };
            AttrType::NumRange(lo, hi)
        }
        other => other.clone(),
    }
}

/// Whether `s` is `#` and six hex digits, in either case.
#[must_use]
pub fn is_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
}

/// Validates a single value against an [`AttrType`].
///
/// Returns `Some(problem)` describing what's wrong, or `None` if the value
/// is acceptable. Public so that mark-attribute validation
/// ([`crate::atlassian::adf_mark_schema`]) can reuse the same shape rules.
///
/// [`AttrType::CondNumRange`] should be resolved via `resolve_attr_type`
/// before reaching here (it needs sibling context this function lacks); if one
/// arrives unresolved, the stricter `when_false` range is applied so the check
/// is never silently permissive.
#[must_use]
pub fn check_value(ty: &AttrType, value: &Value) -> Option<AttrProblem> {
    match ty {
        AttrType::Enum(allowed) => match value.as_str() {
            Some(s) if allowed.contains(&s) => None,
            Some(s) => Some(AttrProblem::NotInEnum {
                allowed: allowed.to_vec(),
                actual: s.to_string(),
            }),
            None => Some(AttrProblem::WrongType { expected: "string" }),
        },
        AttrType::StatusColor => match value.as_str() {
            Some(s) if ENUM_STATUS_COLOR.contains(&s) || is_hex_color(s) => None,
            Some(_) => Some(AttrProblem::BadFormat {
                reason: "expected a named status color or #RRGGBB",
            }),
            None => Some(AttrProblem::WrongType { expected: "string" }),
        },
        AttrType::IntRange(lo, hi) => match value.as_i64() {
            Some(n) if n >= *lo && n <= *hi => None,
            Some(n) => Some(AttrProblem::OutOfRange {
                lo: *lo,
                hi: *hi,
                actual: n,
            }),
            None => Some(AttrProblem::WrongType {
                expected: "integer",
            }),
        },
        AttrType::NumRange(lo, hi) => match value.as_f64() {
            Some(n) if n >= *lo && n <= *hi => None,
            Some(n) => Some(AttrProblem::OutOfRangeF {
                lo: *lo,
                hi: *hi,
                actual: n,
            }),
            None => Some(AttrProblem::WrongType { expected: "number" }),
        },
        AttrType::CondNumRange { when_false, .. } => {
            // Reached only if a conditional type bypassed `resolve_attr_type`
            // (no sibling context). Apply the stricter branch defensively.
            check_value(&AttrType::NumRange(when_false.0, when_false.1), value)
        }
        AttrType::Bool => match value.as_bool() {
            Some(_) => None,
            None => Some(AttrProblem::WrongType { expected: "bool" }),
        },
        AttrType::String => match value.as_str() {
            Some(_) => None,
            None => Some(AttrProblem::WrongType { expected: "string" }),
        },
        AttrType::NonEmptyString => match value.as_str() {
            Some("") => Some(AttrProblem::BadFormat {
                reason: "must not be empty",
            }),
            Some(_) => None,
            None => Some(AttrProblem::WrongType { expected: "string" }),
        },
        AttrType::HexColor => match value.as_str() {
            Some(s) if is_hex_color(s) => None,
            Some(_) => Some(AttrProblem::BadFormat {
                reason: "a colour must be `#rrggbb` (six hex digits), such as `#ff0000`; \
                         named colours, `#rgb` and `rgb()` are not accepted",
            }),
            None => Some(AttrProblem::WrongType { expected: "string" }),
        },
        AttrType::Url => match value.as_str() {
            Some(s) => match url::Url::parse(s) {
                Ok(_) => None,
                Err(_) => Some(AttrProblem::BadFormat {
                    reason: "not a valid URL",
                }),
            },
            None => Some(AttrProblem::WrongType { expected: "string" }),
        },
        AttrType::Object => match value {
            Value::Object(_) => None,
            _ => Some(AttrProblem::WrongType { expected: "object" }),
        },
        AttrType::Free => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(node_type: &str, attrs: Value) -> Vec<AdfSchemaViolation> {
        let mut out = Vec::new();
        validate_attrs(node_type, Some(&attrs), &[], &mut out);
        out
    }

    fn run_no_attrs(node_type: &str) -> Vec<AdfSchemaViolation> {
        let mut out = Vec::new();
        validate_attrs(node_type, None, &[], &mut out);
        out
    }

    #[test]
    fn status_color_accepts_names_and_six_digit_hex() {
        for color in ENUM_STATUS_COLOR
            .iter()
            .copied()
            .chain(["#000000", "#ffffff", "#aB12Cd"])
        {
            assert!(run("status", json!({"text": "Ready", "color": color})).is_empty());
        }
    }

    #[test]
    fn status_color_rejects_malformed_strings_and_wrong_types() {
        for color in [
            "orange",
            "Blue",
            "#fff",
            "#12345678",
            "123456",
            "#12GG34",
            " #123456",
            "#123456\n",
            "#é1234",
            "",
        ] {
            let violations = run("status", json!({"text": "Ready", "color": color}));
            assert!(
                matches!(violations.as_slice(), [AdfSchemaViolation::InvalidAttr {
                attr_name, problem: AttrProblem::BadFormat { .. }, ..
            }] if attr_name == "color"),
                "color={color:?}: {violations:?}"
            );
        }
        for color in [json!(42), json!(true), json!({}), json!([])] {
            let violations = run("status", json!({"text": "Ready", "color": color}));
            assert!(
                matches!(violations.as_slice(), [AdfSchemaViolation::InvalidAttr {
                attr_name, problem: AttrProblem::WrongType { expected: "string" }, ..
            }] if attr_name == "color")
            );
        }
    }

    #[test]
    fn panel_panel_type_known_value_validates() {
        for value in ENUM_PANEL_TYPE {
            assert!(
                run("panel", json!({ "panelType": value })).is_empty(),
                "panelType '{value}' should validate"
            );
        }
    }

    #[test]
    fn panel_panel_type_unknown_value_flagged() {
        let v = run("panel", json!({ "panelType": "purple" }));
        assert_eq!(v.len(), 1);
        match &v[0] {
            AdfSchemaViolation::InvalidAttr {
                node_type,
                attr_name,
                problem,
                ..
            } => {
                assert_eq!(node_type, "panel");
                assert_eq!(attr_name, "panelType");
                assert!(matches!(problem, AttrProblem::NotInEnum { .. }));
            }
            other => panic!("expected InvalidAttr, got {other:?}"),
        }
    }

    #[test]
    fn panel_missing_panel_type_flagged() {
        let v = run("panel", json!({}));
        assert_eq!(v.len(), 1);
        match &v[0] {
            AdfSchemaViolation::MissingAttr {
                node_type,
                attr_name,
                ..
            } => {
                assert_eq!(node_type, "panel");
                assert_eq!(attr_name, "panelType");
            }
            other => panic!("expected MissingAttr, got {other:?}"),
        }
    }

    #[test]
    fn panel_missing_attrs_object_flagged() {
        let v = run_no_attrs("panel");
        assert_eq!(v.len(), 1);
        assert!(matches!(v[0], AdfSchemaViolation::MissingAttr { .. }));
    }

    #[test]
    fn heading_level_in_range_validates() {
        for level in 1_i64..=6 {
            assert!(run("heading", json!({ "level": level })).is_empty());
        }
    }

    #[test]
    fn heading_level_out_of_range_flagged() {
        let v = run("heading", json!({ "level": 7 }));
        assert_eq!(v.len(), 1);
        match &v[0] {
            AdfSchemaViolation::InvalidAttr {
                attr_name, problem, ..
            } => {
                assert_eq!(attr_name, "level");
                assert!(matches!(
                    problem,
                    AttrProblem::OutOfRange {
                        lo: 1,
                        hi: 6,
                        actual: 7
                    }
                ));
            }
            other => panic!("expected InvalidAttr, got {other:?}"),
        }
    }

    #[test]
    fn heading_level_wrong_type_flagged() {
        let v = run("heading", json!({ "level": "two" }));
        assert_eq!(v.len(), 1);
        match &v[0] {
            AdfSchemaViolation::InvalidAttr { problem, .. } => {
                assert!(matches!(
                    problem,
                    AttrProblem::WrongType {
                        expected: "integer"
                    }
                ));
            }
            other => panic!("expected InvalidAttr, got {other:?}"),
        }
    }

    #[test]
    fn heading_missing_level_flagged_as_missing() {
        let v = run("heading", json!({}));
        assert_eq!(v.len(), 1);
        assert!(
            matches!(&v[0], AdfSchemaViolation::MissingAttr { attr_name, .. } if attr_name == "level")
        );
    }

    #[test]
    fn task_item_known_state_validates() {
        for state in ENUM_TASK_STATE {
            assert!(run("taskItem", json!({ "localId": "abc", "state": state })).is_empty());
        }
    }

    #[test]
    fn task_item_unknown_state_flagged() {
        let v = run(
            "taskItem",
            json!({ "localId": "abc", "state": "INPROGRESS" }),
        );
        assert_eq!(v.len(), 1);
        match &v[0] {
            AdfSchemaViolation::InvalidAttr { attr_name, .. } => {
                assert_eq!(attr_name, "state");
            }
            other => panic!("expected InvalidAttr, got {other:?}"),
        }
    }

    #[test]
    fn task_and_decision_nodes_accept_a_missing_or_null_local_id() {
        // Issue rust-works/jiraiya#312: Confluence stores a task written in storage format
        // without a task id as `"localId": null`, and accepts any of these
        // four nodes without one.
        for (node_type, state) in [
            ("taskItem", Some("TODO")),
            ("decisionItem", Some("DECIDED")),
            ("taskList", None),
            ("decisionList", None),
        ] {
            let mut absent = serde_json::Map::new();
            if let Some(state) = state {
                absent.insert("state".to_string(), json!(state));
            }
            let mut null = absent.clone();
            null.insert("localId".to_string(), Value::Null);
            let mut empty = absent.clone();
            empty.insert("localId".to_string(), json!(""));
            for attrs in [absent, null, empty] {
                let attrs = Value::Object(attrs);
                assert!(
                    run(node_type, attrs.clone()).is_empty(),
                    "{node_type} {attrs}"
                );
            }
        }
        assert!(run_no_attrs("taskList").is_empty());
        assert!(run_no_attrs("decisionList").is_empty());
    }

    #[test]
    fn task_and_decision_items_still_need_a_state_and_a_string_local_id() {
        for node_type in ["taskItem", "decisionItem"] {
            let v = run(node_type, json!({ "localId": null }));
            assert!(
                matches!(v.as_slice(), [AdfSchemaViolation::MissingAttr { attr_name, .. }]
                    if attr_name == "state"),
                "{node_type}: {v:?}"
            );
        }
        let v = run("taskList", json!({ "localId": 7 }));
        assert!(
            matches!(v.as_slice(), [AdfSchemaViolation::InvalidAttr { attr_name, .. }]
                if attr_name == "localId"),
            "{v:?}"
        );
    }

    #[test]
    fn media_single_layout_known_validates() {
        assert!(run("mediaSingle", json!({ "layout": "center" })).is_empty());
        assert!(run("mediaSingle", json!({ "layout": "wide" })).is_empty());
    }

    #[test]
    fn media_single_layout_misspelled_flagged() {
        let v = run("mediaSingle", json!({ "layout": "centre" }));
        assert_eq!(v.len(), 1);
        assert!(matches!(
            &v[0],
            AdfSchemaViolation::InvalidAttr { attr_name, .. } if attr_name == "layout"
        ));
    }

    #[test]
    fn media_single_pixel_width_above_100_validates() {
        // The issue #1037 reproducer: real Confluence emits pixel widths well
        // above 100 for editor-sized images. With widthType:pixel the value is
        // unbounded, so width=900 must validate.
        assert!(run(
            "mediaSingle",
            json!({ "layout": "center", "width": 900, "widthType": "pixel" })
        )
        .is_empty());
    }

    #[test]
    fn media_single_percentage_width_above_100_flagged() {
        // The percentage branch (default when widthType is absent, or explicit)
        // still caps at 100 — width=900 must be flagged in both forms.
        for attrs in [
            json!({ "layout": "center", "width": 900 }),
            json!({ "layout": "center", "width": 900, "widthType": "percentage" }),
        ] {
            let v = run("mediaSingle", attrs.clone());
            assert_eq!(v.len(), 1, "expected one violation for {attrs}");
            assert!(matches!(
                &v[0],
                AdfSchemaViolation::InvalidAttr { attr_name, problem, .. }
                    if attr_name == "width"
                        && matches!(problem, AttrProblem::OutOfRangeF { .. })
            ));
        }
    }

    #[test]
    fn check_value_cond_num_range_falls_back_to_strict_branch() {
        // `check_value` has no sibling context, so a `CondNumRange` reaching it
        // directly (bypassing `resolve_attr_type`) applies the stricter
        // `when_false` branch: 900 is rejected, 50 accepted.
        let ty = AttrType::CondNumRange {
            sibling: "widthType",
            equals: "pixel",
            when_true: (0.0, f64::MAX),
            when_false: (0.0, 100.0),
        };
        assert!(matches!(
            check_value(&ty, &json!(900)),
            Some(AttrProblem::OutOfRangeF { .. })
        ));
        assert!(check_value(&ty, &json!(50)).is_none());
    }

    #[test]
    fn media_single_percentage_width_in_range_validates() {
        assert!(run(
            "mediaSingle",
            json!({ "layout": "center", "width": 75, "widthType": "percentage" })
        )
        .is_empty());
        // widthType absent defaults to the percentage branch.
        assert!(run("mediaSingle", json!({ "layout": "center", "width": 75 })).is_empty());
    }

    #[test]
    fn media_type_required() {
        let v = run("media", json!({}));
        assert_eq!(v.len(), 1);
        assert!(matches!(
            &v[0],
            AdfSchemaViolation::MissingAttr { attr_name, .. } if attr_name == "type"
        ));
    }

    #[test]
    fn embed_card_url_format() {
        let card = |url: &str| json!({ "url": url, "layout": "center" });
        assert!(run("embedCard", card("https://example.com")).is_empty());
        let v = run("embedCard", card("not a url"));
        assert_eq!(v.len(), 1);
        match &v[0] {
            AdfSchemaViolation::InvalidAttr { problem, .. } => {
                assert!(matches!(problem, AttrProblem::BadFormat { .. }));
            }
            other => panic!("expected InvalidAttr, got {other:?}"),
        }
    }

    #[test]
    fn embed_card_requires_a_layout_the_schema_lists() {
        for layout in ENUM_CARD_LAYOUT {
            let attrs = json!({ "url": "https://example.com", "layout": layout });
            assert!(run("embedCard", attrs).is_empty(), "{layout}");
        }
        let v = run("embedCard", json!({ "url": "https://example.com" }));
        assert!(matches!(
            &v[..],
            [AdfSchemaViolation::MissingAttr { attr_name, .. }] if attr_name == "layout"
        ));
        let attrs = json!({ "url": "https://example.com", "layout": "default" });
        assert!(matches!(
            &run("embedCard", attrs)[..],
            [AdfSchemaViolation::InvalidAttr {
                problem: AttrProblem::NotInEnum { .. },
                ..
            }]
        ));
    }

    #[test]
    fn cards_need_something_to_show() {
        let missing = |node_type: &str, attrs: Value| -> Vec<String> {
            run(node_type, attrs)
                .into_iter()
                .map(|v| match v {
                    AdfSchemaViolation::MissingAttr { attr_name, .. } => attr_name,
                    other => panic!("expected MissingAttr, got {other:?}"),
                })
                .collect()
        };
        for node_type in ["blockCard", "inlineCard"] {
            assert_eq!(missing(node_type, json!({})), ["url"]);
            assert_eq!(missing(node_type, json!({ "url": null })), ["url"]);
            assert!(missing(node_type, json!({ "data": {} })).is_empty());
        }
        let datasource = json!({"id": "i", "parameters": {}, "views": [{"type": "table"}]});
        assert!(missing("blockCard", json!({ "datasource": datasource })).is_empty());
        assert_eq!(
            missing("blockCard", json!({ "datasource": {"id": "i"} })),
            ["datasource.parameters", "datasource.views"]
        );
    }

    #[test]
    fn layout_column_width_in_range() {
        assert!(run("layoutColumn", json!({ "width": 33.3 })).is_empty());
        let v = run("layoutColumn", json!({ "width": 150 }));
        assert_eq!(v.len(), 1);
        assert!(matches!(
            &v[0],
            AdfSchemaViolation::InvalidAttr {
                problem: AttrProblem::OutOfRangeF { .. },
                ..
            }
        ));
    }

    #[test]
    fn ordered_list_order_optional() {
        assert!(run("orderedList", json!({})).is_empty());
        assert!(run("orderedList", json!({ "order": 5 })).is_empty());
        // Negative not in our IntRange(0, MAX) — flagged.
        let v = run("orderedList", json!({ "order": -1 }));
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn unknown_node_type_is_permissive() {
        assert!(run("madeUpNode", json!({ "anyField": "anyValue" })).is_empty());
    }

    #[test]
    fn unknown_field_under_known_node_is_permissive() {
        // panel only declares panelType; an extra unknown field is ignored.
        assert!(run("panel", json!({ "panelType": "info", "futureField": "ok" })).is_empty());
    }

    #[test]
    fn null_attribute_treated_as_absent() {
        // status.localId is optional; null is fine.
        assert!(run(
            "status",
            json!({ "text": "hi", "color": "blue", "localId": null })
        )
        .is_empty());
        // status.color is required; null is treated as absent → MissingAttr.
        let v = run("status", json!({ "text": "hi", "color": null }));
        assert!(matches!(
            &v[0],
            AdfSchemaViolation::MissingAttr { attr_name, .. } if attr_name == "color"
        ));
    }

    #[test]
    fn attrs_array_treated_as_invalid_object() {
        // Wrong-shape attrs (not an object): every required field flagged
        // missing.
        let mut out = Vec::new();
        validate_attrs("panel", Some(&json!([1, 2, 3])), &[], &mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            &out[0],
            AdfSchemaViolation::MissingAttr { attr_name, .. } if attr_name == "panelType"
        ));
    }

    #[test]
    fn attr_problem_display_messages() {
        let p = AttrProblem::NotInEnum {
            allowed: vec!["info", "note"],
            actual: "purple".to_string(),
        };
        let s = p.to_string();
        assert!(s.contains("'purple'"), "got: {s}");
        assert!(s.contains("'info'"), "got: {s}");

        let p = AttrProblem::OutOfRange {
            lo: 1,
            hi: 6,
            actual: 7,
        };
        assert!(p.to_string().contains("[1, 6]"));

        let p = AttrProblem::BadFormat {
            reason: "not a valid URL",
        };
        assert_eq!(p.to_string(), "not a valid URL");

        let p = AttrProblem::WrongType {
            expected: "integer",
        };
        assert!(p.to_string().contains("integer"));
    }

    #[test]
    fn attr_problem_out_of_range_f_display() {
        // Float-range Display arm — never exercised by the per-node fixture
        // tests above because their NumRange tests trigger the message
        // through the field validator, not directly. Cover it here.
        let p = AttrProblem::OutOfRangeF {
            lo: 0.0,
            hi: 100.0,
            actual: 200.0,
        };
        let s = p.to_string();
        assert!(s.contains("200"), "got: {s}");
        assert!(s.contains("[0, 100]"), "got: {s}");
    }

    // ── check_value: WrongType arms for every AttrType ──────────────
    //
    // Covers the `None =>` branch of each match in `check_value` that
    // converts a wrongly-typed JSON value into `AttrProblem::WrongType`.
    // Most of these aren't reachable via the per-node fixture tests
    // because each declared field is exercised with the *correct* shape;
    // these tests drive `check_value` directly with a deliberately
    // wrong value.

    #[test]
    fn check_value_enum_wrong_type_for_non_string() {
        let ty = AttrType::Enum(&["a", "b"]);
        let p = check_value(&ty, &json!(123)).expect("should reject");
        assert!(matches!(p, AttrProblem::WrongType { expected: "string" }));
    }

    #[test]
    fn check_value_int_range_wrong_type_for_non_integer() {
        let ty = AttrType::IntRange(0, 10);
        let p = check_value(&ty, &json!("abc")).expect("should reject");
        assert!(matches!(
            p,
            AttrProblem::WrongType {
                expected: "integer"
            }
        ));
    }

    #[test]
    fn check_value_num_range_wrong_type_for_non_number() {
        let ty = AttrType::NumRange(0.0, 100.0);
        let p = check_value(&ty, &json!("abc")).expect("should reject");
        assert!(matches!(p, AttrProblem::WrongType { expected: "number" }));
    }

    #[test]
    fn check_value_bool_arms() {
        let ty = AttrType::Bool;
        assert!(check_value(&ty, &json!(true)).is_none());
        let p = check_value(&ty, &json!("yes")).expect("should reject");
        assert!(matches!(p, AttrProblem::WrongType { expected: "bool" }));
    }

    #[test]
    fn check_value_string_arms() {
        let ty = AttrType::String;
        assert!(check_value(&ty, &json!("hi")).is_none());
        let p = check_value(&ty, &json!(42)).expect("should reject");
        assert!(matches!(p, AttrProblem::WrongType { expected: "string" }));
    }

    #[test]
    fn check_value_url_wrong_type_for_non_string() {
        let ty = AttrType::Url;
        let p = check_value(&ty, &json!(42)).expect("should reject");
        assert!(matches!(p, AttrProblem::WrongType { expected: "string" }));
    }

    #[test]
    fn check_value_object_arms() {
        let ty = AttrType::Object;
        assert!(check_value(&ty, &json!({"k": "v"})).is_none());
        let p = check_value(&ty, &json!([1, 2])).expect("should reject");
        assert!(matches!(p, AttrProblem::WrongType { expected: "object" }));
    }

    #[test]
    fn multi_bodied_extension_attrs_are_checked() {
        let ok = json!({
            "extensionType": "com.atlassian.confluence.macro.core",
            "extensionKey": "tabs",
            "layout": "default",
            "parameters": {"macroParams": {}},
            "localId": "a1b2c3"
        });
        assert!(run("multiBodiedExtension", ok).is_empty());

        let violations = run(
            "multiBodiedExtension",
            json!({"extensionType": "com.atlassian.confluence.macro.core", "layout": "narrow"}),
        );
        assert!(
            matches!(violations.as_slice(), [
                AdfSchemaViolation::MissingAttr { attr_name: missing, .. },
                AdfSchemaViolation::InvalidAttr {
                    attr_name: invalid,
                    problem: AttrProblem::NotInEnum { .. },
                    ..
                },
            ] if missing == "extensionKey" && invalid == "layout"),
            "got: {violations:?}"
        );
    }

    #[test]
    fn check_value_free_accepts_anything() {
        let ty = AttrType::Free;
        assert!(check_value(&ty, &json!(null)).is_none());
        assert!(check_value(&ty, &json!(42)).is_none());
        assert!(check_value(&ty, &json!("x")).is_none());
        assert!(check_value(&ty, &json!({"k": "v"})).is_none());
        assert!(check_value(&ty, &json!([1, 2, 3])).is_none());
    }

    // ---- Required ids and values (issue rust-works/jiraiya#184) ----------

    /// The (attribute, problem) of each violation in `v`: the problem of an
    /// invalid attribute, or `missing`, read from the message's last quoted
    /// name, for a missing one.
    fn problems(v: &[AdfSchemaViolation]) -> Vec<(String, String)> {
        v.iter()
            .map(|v| match v {
                AdfSchemaViolation::InvalidAttr {
                    attr_name, problem, ..
                } => (attr_name.clone(), problem.to_string()),
                other => {
                    let message = other.to_string();
                    let name = message.rsplit('\'').nth(1).unwrap_or_default();
                    (name.to_string(), "missing".to_string())
                }
            })
            .collect()
    }

    fn pair(attr: &str, problem: &str) -> (String, String) {
        (attr.to_string(), problem.to_string())
    }

    #[test]
    fn date_timestamp_must_not_be_empty() {
        assert!(run("date", json!({"timestamp": "1767225600000"})).is_empty());
        // Jira stores any other string, so only Confluence checks the digits.
        assert!(run("date", json!({"timestamp": "2026-13-45"})).is_empty());
        assert_eq!(
            problems(&run("date", json!({"timestamp": ""}))),
            vec![pair("timestamp", "must not be empty")]
        );
    }

    #[test]
    fn mention_id_must_not_be_empty() {
        assert!(run("mention", json!({"id": "abc"})).is_empty());
        // Confluence stores a blank id as sent.
        assert!(run("mention", json!({"id": " "})).is_empty());
        assert_eq!(
            problems(&run("mention", json!({"id": ""}))),
            vec![pair("id", "must not be empty")]
        );
        assert_eq!(
            problems(&run("mention", json!({"id": 7}))),
            vec![pair("id", "value has wrong type (expected string)")]
        );
    }

    #[test]
    fn file_media_needs_id_and_collection() {
        for media_type in ["file", "link"] {
            assert!(run(
                "media",
                json!({"type": media_type, "id": "a", "collection": ""})
            )
            .is_empty());
            assert_eq!(
                problems(&run("media", json!({"type": media_type}))),
                vec![pair("id", "missing"), pair("collection", "missing")],
                "{media_type}"
            );
            assert_eq!(
                problems(&run(
                    "media",
                    json!({"type": media_type, "id": "", "collection": null})
                )),
                vec![
                    pair("collection", "missing"),
                    pair("id", "must not be empty")
                ],
                "{media_type}"
            );
        }
        assert!(run(
            "media",
            json!({"type": "external", "url": "https://example.com/a.png"})
        )
        .is_empty());
    }

    #[test]
    fn inline_media_needs_id_and_collection_unless_external() {
        for attrs in [
            json!({"type": "file", "id": "a", "collection": "c"}),
            // Confluence returns its inline media with no `type`.
            json!({"id": "a", "collection": ""}),
            json!({"type": "external", "url": "https://example.com/a.pdf"}),
        ] {
            assert!(run("mediaInline", attrs.clone()).is_empty(), "{attrs}");
        }
        for attrs in [json!({"type": "file"}), json!({"type": "image"}), json!({})] {
            assert_eq!(
                problems(&run("mediaInline", attrs.clone())),
                vec![pair("id", "missing"), pair("collection", "missing")],
                "{attrs}"
            );
        }
        assert_eq!(
            problems(&run_no_attrs("mediaInline")),
            vec![pair("id", "missing"), pair("collection", "missing")]
        );
        assert_eq!(
            problems(&run("mediaInline", json!({"id": "", "collection": ""}))),
            vec![pair("id", "must not be empty")]
        );
    }

    #[test]
    fn check_value_hex_color_arms() {
        assert_eq!(check_value(&AttrType::HexColor, &json!("#00FFaa")), None);
        assert!(matches!(
            check_value(&AttrType::HexColor, &json!("#0fa")),
            Some(AttrProblem::BadFormat { reason }) if reason.contains("`#rrggbb`")
        ));
        assert_eq!(
            check_value(&AttrType::HexColor, &json!(255)),
            Some(AttrProblem::WrongType { expected: "string" })
        );
        assert!(is_hex_color("#abcdef"));
        assert!(!is_hex_color("#abcdeg"));
        assert!(!is_hex_color("abcdef1"));
    }
}
