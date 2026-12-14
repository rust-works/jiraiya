//! `mediaSingle` ↔ an image on a line of its own, `![alt](url){…}`, with an
//! optional `:::caption` under it, and `mediaInline` ↔ `:media-inline`. A file
//! image among other text is read as a `mediaInline` too ([`InlineImage`]),
//! except in a caption, which holds none ([`CaptionImage`]).
//!
//! The `{…}` block holds what the image syntax cannot: the attributes of the
//! `mediaSingle` and of its `media`, and their marks.  An image that carries
//! something the block has no key for is preserved as JSON, so that nothing of
//! it is lost.

use serde_json::{json, Map, Value};

use super::escape::{
    escape_directive_text, link_destination, split_destination, unescape_directive_text,
};
use super::{
    excerpt, find_link_end, fmt_numeric_attr, image_alt_end, link_mark, maybe_push_local_id,
    parse_image_syntax, parse_numeric_attr, read_image, render_caption_content,
    report_ignored_attrs, try_parse_link, unescape_destination, unless_number, AttrsRead,
    ReadImage, RenderOptions,
};
use crate::atlassian::adf::{is_editor_attr, AdfMark, AdfNode};
use crate::atlassian::attrs::{format_kv, format_quoted, parse_attrs, Attrs};
use crate::atlassian::directive::find_closing_bracket;
use crate::atlassian::media_embed::{attachment_spec, classify_target, ImageTarget};
use crate::atlassian::warnings;

/// The key of a link on the `media`.
const LINK: &str = "link";
/// The key of a link on the `mediaSingle` around it.
const OUTER_LINK: &str = "mediaLink";

/// The keys of the attributes block of a file image, and the `media` attribute
/// each holds.
const FILE_ATTRS: [(&str, &str); 5] = [
    ("id", "id"),
    ("collection", "collection"),
    ("occurrenceKey", "occurrenceKey"),
    ("height", "height"),
    ("width", "width"),
];

/// The same for an external image, whose `width` is the `mediaSingle`'s.
const EXTERNAL_ATTRS: [(&str, &str); 2] = [("imageWidth", "width"), ("imageHeight", "height")];

/// Whether an attribute of a `media` holds a number.
fn is_dimension(attr: &str) -> bool {
    matches!(attr, "width" | "height")
}

// ── JFM → ADF ───────────────────────────────────────────────────────

/// How many values of `name` an image reads: each `annotation-id` is a
/// comment, and the `annotation-type` in the same place among the types is its
/// type ([`media_marks`]). One `annotation-type` with no comment is read only
/// to say that it needs one ([`image_value_unusable`]).
fn image_values_read(attrs: &Attrs, name: &str) -> usize {
    match name {
        "annotation-id" => usize::MAX,
        "annotation-type" => attrs.get_all("annotation-id").len().max(1),
        _ => 1,
    }
}

/// How an image, with the attributes `attrs`, reads `name` if it cannot use
/// `value` for it: the dimensions and the border size are numbers
/// ([`is_dimension`], [`super::build_border_marks`]), and a comment's type
/// needs the comment.
fn image_value_unusable(attrs: &Attrs, name: &str, value: &str) -> Option<&'static str> {
    match name {
        "annotation-type" => attrs
            .get("annotation-id")
            .is_none()
            .then_some("with an `annotation-id`"),
        "width" | "height" | "mediaWidth" | "imageWidth" | "imageHeight" | "border-size" => {
            unless_number(value)
        }
        _ => None,
    }
}

/// What a file image, one with `type=file` or an `id`, reads
/// ([`parse_media_single_from_line`]).
pub(super) const FILE_IMAGE_READS: AttrsRead = AttrsRead {
    values_read: image_values_read,
    unusable: |attrs, name, value| match name {
        "type" => (value != "file").then_some("as `type=file`"),
        _ => image_value_unusable(attrs, name, value),
    },
    elsewhere: |name, flag| match (name, flag) {
        ("imageWidth", false) => Some("write `width` on a file image"),
        ("imageHeight", false) => Some("write `height` on a file image"),
        _ => None,
    },
    ..AttrsRead::keys(
        "file image",
        &[
            "type",
            "id",
            "collection",
            "occurrenceKey",
            "height",
            "width",
            "mediaWidth",
            "localId",
            "layout",
            "widthType",
            "mode",
            LINK,
            OUTER_LINK,
            "annotation-id",
            "annotation-type",
            "border-color",
            "border-size",
        ],
    )
};

/// What an external image reads ([`parse_media_single_from_line`]).
pub(super) const EXTERNAL_IMAGE_READS: AttrsRead = AttrsRead {
    values_read: image_values_read,
    unusable: |attrs, name, value| match name {
        "type" => (value != "external").then_some("as `type=external` or `type=file`"),
        _ => image_value_unusable(attrs, name, value),
    },
    elsewhere: |name, flag| match (name, flag) {
        ("height", false) => Some("write `imageHeight` on an external image"),
        ("mediaWidth", false) => Some("write `width` on an external image"),
        ("collection" | "occurrenceKey", false) => {
            Some("only a file image, one with an `id`, reads it")
        }
        _ => None,
    },
    ..AttrsRead::keys(
        "external image",
        &[
            "type",
            "imageWidth",
            "imageHeight",
            "width",
            "localId",
            "layout",
            "widthType",
            "mode",
            LINK,
            OUTER_LINK,
            "annotation-id",
            "annotation-type",
            "border-color",
            "border-size",
        ],
    )
};

/// The warnings for what reading an image line drops: its title, which ADF
/// has no place for, and the attributes it ignores or cannot read. The caller
/// reports them once it keeps the image, since a check of whether a line is an
/// image does not.
#[derive(Debug)]
pub(super) struct ImageWarnings {
    /// The warning for the title, if there is one.
    title: Option<String>,
    /// The warning for the address of a file image, if it has one.
    address: Option<String>,
    /// The attributes written on the image.
    attrs: Attrs,
    /// Whether it is a file image.
    file: bool,
    /// The line, trimmed, as written.
    line: String,
    /// The image's alt text, as written.
    alt: String,
}

impl ImageWarnings {
    /// Reports each warning.
    pub(super) fn report(self) {
        for dropped in [self.title, self.address].into_iter().flatten() {
            warnings::report(dropped);
        }
        let read = if self.file {
            &FILE_IMAGE_READS
        } else {
            &EXTERNAL_IMAGE_READS
        };
        // The line as written, with its alt text shortened.
        let quote = self.line.replacen(
            &format!("![{}]", self.alt),
            &format!("![{}]", excerpt(&self.alt)),
            1,
        );
        report_ignored_attrs(&self.attrs, &quote, read);
    }
}

/// Whether an image with the attributes `attrs` shows a stored file.
pub(crate) fn is_file_image(attrs: &Attrs) -> bool {
    attrs.get("type") == Some("file") || attrs.get("id").is_some()
}

/// Tries to parse a line as a block-level image and return a mediaSingle ADF node.
/// Used by both block parsing and list item parsing.
///
/// The line has to hold nothing but the image and its attributes (and perhaps a
/// hardBreak, which has nothing to break after a block): text beside them would
/// be lost, so such a line is a paragraph's.
///
/// A linked image, `[![alt](url)](page)`, is the image with a link on its
/// `media`, as `{link=page}` writes it.
///
/// Returns the node with the warnings for what it drops, for the caller to
/// report once it keeps the node.
pub(super) fn parse_media_single_from_line(line: &str) -> Option<(AdfNode, ImageWarnings)> {
    let line = line.trim();
    if line.starts_with("[![") {
        return parse_linked_image(line);
    }
    if !line.starts_with("![") {
        return None;
    }

    let (written_alt, written) = parse_image_syntax(line)?;
    let (destination, title) = split_destination(written);
    let url = unescape_destination(destination);
    let alt = unescape_directive_text(written_alt);

    let paren_open = image_alt_end(line)? + 1; // index of '('
    let img_end = find_link_end(line, paren_open)? + 1;
    let after_img = line[img_end..].trim_start();
    let (attrs_end, attrs) = match parse_attrs(after_img, 0) {
        Some((end, attrs)) => (end, attrs),
        None => (0, Attrs::default()),
    };
    if !matches!(after_img[attrs_end..].trim(), "" | "\\") {
        return None;
    }

    let title = title.filter(|title| !title.is_empty()).map(|title| {
        format!("An image has no title in ADF, so {title:?} is dropped from the image {url}")
    });

    // Confluence file attachment, or an external image.
    let is_file = is_file_image(&attrs);
    let mut media = Map::new();
    let mut single = Map::new();
    if is_file {
        media.insert("type".to_string(), json!("file"));
    } else {
        media.insert("type".to_string(), json!("external"));
        media.insert("url".to_string(), json!(url));
    }
    if !alt.is_empty() {
        media.insert("alt".to_string(), json!(alt));
    }
    let media_keys: &[(&str, &str)] = if is_file {
        &FILE_ATTRS
    } else {
        &EXTERNAL_ATTRS
    };
    for &(key, attr) in media_keys {
        let Some(value) = attrs.get(key) else {
            continue;
        };
        if !is_dimension(attr) {
            media.insert(attr.to_string(), json!(value));
        } else if let Some(number) = parse_numeric_attr(value) {
            media.insert(attr.to_string(), number);
        }
    }
    if let Some(local_id) = attrs.get("localId") {
        media.insert("localId".to_string(), json!(local_id));
    }

    single.insert(
        "layout".to_string(),
        json!(attrs.get("layout").unwrap_or("center")),
    );
    let width_key = if is_file { "mediaWidth" } else { "width" };
    if let Some(width) = attrs.get(width_key).and_then(parse_numeric_attr) {
        single.insert("width".to_string(), width);
    }
    for key in ["widthType", "mode"] {
        if let Some(value) = attrs.get(key) {
            single.insert(key.to_string(), json!(value));
        }
    }

    let media_marks = media_marks(&attrs);
    let node = AdfNode {
        node_type: "mediaSingle".to_string(),
        attrs: Some(Value::Object(single)),
        content: Some(vec![AdfNode {
            node_type: "media".to_string(),
            attrs: Some(Value::Object(media)),
            content: None,
            text: None,
            marks: (!media_marks.is_empty()).then_some(media_marks),
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        }]),
        text: None,
        marks: attrs.get(OUTER_LINK).map(|href| vec![AdfMark::link(href)]),
        local_id: None,
        parameters: None,
        extra: serde_json::Map::new(),
    };
    // A file is found by its `id`, not an address.
    let address = (is_file && !url.is_empty())
        .then(|| format!("A file image has no address in ADF, so {url} is dropped from the image"));
    let warnings = ImageWarnings {
        title,
        address,
        attrs,
        file: is_file,
        line: line.to_string(),
        alt: written_alt.to_string(),
    };
    Some((node, warnings))
}

/// [`parse_media_single_from_line`] for `[![alt](url)](page)`.  Attributes may
/// follow the image or the link.  `None` if the link holds more than an image,
/// or the image has a link already.
fn parse_linked_image(line: &str) -> Option<(AdfNode, ImageWarnings)> {
    let (end, image, written) = try_parse_link(line, 0)?;
    let image = image.trim();
    if !image.starts_with("![") || split_destination(written).0.trim().is_empty() {
        return None;
    }
    let (mut node, mut warnings) =
        parse_media_single_from_line(&format!("{image}{}", &line[end..]))?;
    let media = node.content.as_mut()?.first_mut()?;
    let marks = media.marks.get_or_insert_with(Vec::new);
    if marks.iter().any(|mark| mark.mark_type == "link") {
        return None;
    }
    marks.insert(0, link_mark(written));
    // The warnings quote the line as written, with its link.
    warnings.line = line.to_string();
    Some((node, warnings))
}

/// The marks of an image's `media`, in the order their keys are written.
fn media_marks(attrs: &Attrs) -> Vec<AdfMark> {
    let ids = attrs.get_all("annotation-id");
    let types = attrs.get_all("annotation-type");
    let mut annotations = 0;
    let mut marks: Vec<AdfMark> = Vec::new();
    for key in attrs.keys_in_order() {
        let has = |mark_type: &str| marks.iter().any(|m| m.mark_type == mark_type);
        match key {
            LINK if !has("link") => marks.extend(attrs.get(LINK).map(AdfMark::link)),
            "annotation-id" => {
                if let Some(id) = ids.get(annotations) {
                    let kind = types.get(annotations).copied().unwrap_or("inlineComment");
                    marks.push(AdfMark::annotation(id, kind));
                }
                annotations += 1;
            }
            "border-color" | "border-size" if !has("border") => {
                marks.extend(super::build_border_marks(attrs));
            }
            _ => {}
        }
    }
    marks
}

// ── An image among other text ───────────────────────────────────────

/// An `![alt](url){…}` among other text.
struct AmongText<'a> {
    image: ReadImage<'a>,
    /// How many bytes of the text it and its attributes take.
    len: usize,
    attrs: Attrs,
}

impl<'a> AmongText<'a> {
    /// The image that `text` starts with. Its brackets have to pair: where the
    /// alt text of a block image may hold a lone `[`, a stray `![` among text
    /// would take a later link or image for its own.
    fn read(text: &'a str) -> Option<Self> {
        let image = read_image(text)?;
        if find_closing_bracket(&text[1..]) != Some(image.alt.len() + 1) {
            return None;
        }
        let (len, attrs) = text[image.len..]
            .starts_with('{')
            .then(|| parse_attrs(text, image.len))
            .flatten()
            .unwrap_or_else(|| (image.len, Attrs::default()));
        Some(Self { image, len, attrs })
    }
}

/// A file image among other text, which is inline media
/// (rust-works/jiraiya#947).
pub(super) struct InlineImage {
    /// How many bytes of the text the image and its attributes take.
    pub(super) len: usize,
}

impl InlineImage {
    /// The image that `text` starts with, if it is one of these. It reports
    /// nothing, so it also answers whether text would read as one.
    pub(super) fn read(text: &str) -> Option<Self> {
        let found = AmongText::read(text)?;
        is_file_image(&found.attrs).then_some(Self { len: found.len })
    }

    /// The `mediaInline` for the image, `text` being what [`Self::read`] was
    /// given. Reports what it cannot hold.
    pub(super) fn into_node(self, text: &str) -> Option<AdfNode> {
        let written = &text[..self.len];
        // Read as the block image it would be on a line of its own.
        let (single, warnings) = parse_media_single_from_line(written)?;
        let named = match single.content.as_ref()?.first()?.attrs.as_ref()?["alt"].as_str() {
            Some(alt) => format!("The image {:?}", excerpt(alt)),
            None => "An image with no alt text".to_string(),
        };
        let link = warnings.attrs.get(LINK);
        let dropped: Vec<&str> = ["layout", "mediaWidth", "widthType", "mode", OUTER_LINK]
            .into_iter()
            .filter(|&key| {
                warnings.attrs.get(key).is_some_and(|value| match key {
                    "layout" => value != "center",
                    // One node has one link, and `link` is it.
                    OUTER_LINK => link.is_some_and(|link| link != value),
                    _ => true,
                })
            })
            .collect();
        warnings.report();
        warnings::report(format!(
            "{named} is not on a line of its own, so it is written as an inline image \
             (`mediaInline`), which shows among the text; for a block image, put it on a line \
             of its own"
        ));
        if !dropped.is_empty() {
            warnings::report(format!(
                "{named} is written inline, where it cannot have these, so they are dropped: \
                 `{}`",
                dropped.join("`, `")
            ));
        }

        let mut media = single.content?.into_iter().next()?;
        let mut attrs = media.attrs.take()?;
        // `image` is the type both products show as a picture in the line.
        attrs["type"] = json!("image");
        let mut marks = media.marks.take().unwrap_or_default();
        // A `mediaLink` is the same link here: there is one node to carry it.
        if !marks.iter().any(|mark| mark.mark_type == "link") {
            marks.extend(single.marks.into_iter().flatten());
        }
        let mut node = AdfNode::media_inline(attrs);
        node.marks = (!marks.is_empty()).then_some(marks);
        Some(node)
    }
}

/// Warns that the `attachment:` image among other text, its address and title
/// `written`, is the link it is read as, not a picture.
pub(super) fn report_unembedded_attachment(written: &str) {
    let url = unescape_destination(split_destination(written).0);
    if attachment_spec(url.trim()).is_some() {
        warnings::report(format!(
            "`{url}` is not embedded here, so the image among other text is written as a link to \
             that address, which shows no picture"
        ));
    }
}

/// An image among the text of a caption that shows a file: a file image, or one
/// of an `attachment:` or a local path. A caption holds no `mediaInline`, so it
/// is its alt text there (rust-works/jiraiya#947). An image with any other
/// address is read as the link it is among text.
pub(super) struct CaptionImage {
    /// How many bytes of the text the image and its attributes take.
    pub(super) len: usize,
    alt: String,
    /// What the warning says to show outside the caption.
    shown: String,
    /// The address the image links to, which the text takes.
    link: Option<String>,
}

impl CaptionImage {
    /// The image that `text` starts with, if it is one of these. It reports
    /// nothing.
    pub(super) fn read(text: &str) -> Option<Self> {
        let found = AmongText::read(text)?;
        let url = found.image.url.trim();
        let file = is_file_image(&found.attrs);
        let path = matches!(classify_target(url), ImageTarget::LocalPath(_));
        let link = found
            .attrs
            .get(LINK)
            .or_else(|| found.attrs.get(OUTER_LINK));
        (file || path || attachment_spec(url).is_some()).then(|| Self {
            len: found.len,
            alt: unescape_directive_text(found.image.alt).into_owned(),
            shown: if file {
                "it".to_string()
            } else {
                format!("`{url}`")
            },
            link: link.filter(|href| !href.is_empty()).map(str::to_string),
        })
    }

    /// The text for the image, linked where the image is, or `None` without
    /// either. Warns of the image.
    pub(super) fn into_node(self) -> Option<AdfNode> {
        let Self {
            alt, shown, link, ..
        } = self;
        let named = if alt.is_empty() {
            "An image with no alt text".to_string()
        } else {
            format!("The image {:?}", excerpt(&alt))
        };
        let instead = match (alt.is_empty(), link.is_some()) {
            (true, false) => "it is left out",
            (true, true) => "only the address of its link is kept",
            (false, false) => "it is replaced by its alt text",
            (false, true) => "it is replaced by its alt text, which keeps its link",
        };
        warnings::report(format!(
            "{named} is in a caption, and a caption cannot hold an image, so {instead}; to show \
             {shown}, put the image outside the caption"
        ));
        match link {
            Some(href) => {
                let text = if alt.is_empty() { &href } else { &alt };
                Some(AdfNode::text_with_marks(text, vec![AdfMark::link(&href)]))
            }
            None => (!alt.is_empty()).then(|| AdfNode::text(&alt)),
        }
    }
}

// ── ADF → JFM ───────────────────────────────────────────────────────

/// Whether an attribute's value is of the type an image can write.
type Fits = fn(&Value) -> bool;

/// Whether `node` has nothing but the attributes `allowed` names, each of the
/// type it says.
fn has_only_attrs(node: &AdfNode, allowed: &[(&str, Fits)]) -> bool {
    if !node.extra.is_empty() {
        return false;
    }
    let Some(attrs) = node.attrs.as_ref() else {
        return true;
    };
    attrs.as_object().is_some_and(|attrs| {
        attrs.iter().all(|(key, value)| {
            is_editor_attr(key)
                || allowed
                    .iter()
                    .any(|(name, fits)| name == key && fits(value))
        })
    })
}

/// Whether `mark` has the string attributes `names` and no others.
fn has_string_attrs(mark: &AdfMark, names: &[&str]) -> bool {
    mark.extra.is_empty()
        && mark
            .attrs
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|attrs| {
                names
                    .iter()
                    .all(|name| attrs.get(*name).is_some_and(Value::is_string))
                    && attrs
                        .keys()
                        .all(|key| is_editor_attr(key) || names.contains(&key.as_str()))
            })
}

fn is_writable_media_mark(mark: &AdfMark) -> bool {
    match mark.mark_type.as_str() {
        "link" => has_string_attrs(mark, &["href"]),
        "annotation" => has_string_attrs(mark, &["id", "annotationType"]),
        "border" => {
            mark.extra.is_empty()
                && mark
                    .attrs
                    .as_ref()
                    .and_then(Value::as_object)
                    .is_some_and(|attrs| {
                        attrs.iter().all(|(key, value)| match key.as_str() {
                            "color" => value.is_string(),
                            "size" => value.is_number(),
                            _ => false,
                        }) && !attrs.is_empty()
                    })
        }
        _ => false,
    }
}

fn count(marks: &[AdfMark], mark_type: &str) -> usize {
    marks.iter().filter(|m| m.mark_type == mark_type).count()
}

fn is_bare(node: &AdfNode) -> bool {
    node.text.is_none()
        && node.local_id.is_none()
        && node.parameters.is_none()
        && node.extra.is_empty()
}

fn is_writable_media(media: &AdfNode) -> bool {
    let string: Fits = Value::is_string;
    let number: Fits = Value::is_number;
    let file = media.attrs.as_ref().is_some_and(|a| a["type"] == "file");
    let allowed: &[(&str, Fits)] = if file {
        &[
            ("type", string),
            ("id", string),
            ("collection", string),
            ("occurrenceKey", string),
            ("alt", string),
            ("localId", string),
            ("width", number),
            ("height", number),
        ]
    } else {
        &[
            ("type", |v| v == "external"),
            ("url", string),
            ("alt", string),
            ("localId", string),
            ("width", number),
            ("height", number),
        ]
    };
    let marks = media.marks.as_deref().unwrap_or_default();
    media.node_type == "media"
        && media.attrs.is_some()
        && media.content.is_none()
        && is_bare(media)
        && has_only_attrs(media, allowed)
        && marks.iter().all(is_writable_media_mark)
        && count(marks, "link") <= 1
        && count(marks, "border") <= 1
}

/// Whether an image's syntax can hold the whole of a `mediaSingle`.
fn is_writable(node: &AdfNode) -> bool {
    let string: Fits = Value::is_string;
    let number: Fits = Value::is_number;
    let marks = node.marks.as_deref().unwrap_or_default();
    let content = node.content.as_deref().unwrap_or_default();
    let caption_fits = |caption: &AdfNode| {
        caption.node_type == "caption"
            && caption.marks.is_none()
            && is_bare(caption)
            && has_only_attrs(caption, &[("localId", string)])
    };
    is_bare(node)
        && has_only_attrs(
            node,
            &[
                ("layout", string),
                ("width", number),
                ("widthType", string),
                ("mode", string),
                ("localId", string),
            ],
        )
        && marks.len() <= 1
        && marks
            .iter()
            .all(|m| m.mark_type == "link" && has_string_attrs(m, &["href"]))
        && match content {
            [media] => is_writable_media(media),
            [media, caption] => is_writable_media(media) && caption_fits(caption),
            _ => false,
        }
}

/// Writes a `mediaSingle` as an image line and its caption, without the
/// `mediaSingle`'s own `localId`, which goes on the line below a block.
///
/// Returns `false`, writing nothing, for one the syntax cannot hold.
pub(super) fn render_media_single(
    node: &AdfNode,
    output: &mut String,
    opts: &RenderOptions,
) -> bool {
    if !is_writable(node) {
        return false;
    }
    for child in node.content.iter().flatten() {
        if child.node_type == "media" {
            render_media(child, node, output, opts);
            continue;
        }
        let mut parts = Vec::new();
        if let Some(ref attrs) = child.attrs {
            maybe_push_local_id(attrs, &mut parts, opts);
        }
        if parts.is_empty() {
            output.push_str(":::caption\n");
        } else {
            output.push_str(&format!(":::caption{{{}}}\n", parts.join(" ")));
        }
        if let Some(ref content) = child.content {
            render_caption_content(content, output, opts);
        }
        output.push_str(":::\n");
    }
    true
}

/// Writes the image line of a `media` and the `mediaSingle` around it.
fn render_media(media: &AdfNode, single: &AdfNode, output: &mut String, opts: &RenderOptions) {
    let empty = json!({});
    let attrs = media.attrs.as_ref().unwrap_or(&empty);
    let text = |key: &str| attrs.get(key).and_then(Value::as_str);
    let is_file = text("type") == Some("file");
    let alt = escape_directive_text(text("alt").unwrap_or(""));

    let mut parts = Vec::new();
    let media_keys: &[(&str, &str)] = if is_file {
        output.push_str(&format!("![{alt}]()"));
        parts.push("type=file".to_string());
        &FILE_ATTRS
    } else {
        let destination = link_destination(text("url").unwrap_or(""), &[], false);
        output.push_str(&format!("![{alt}]({destination})"));
        &[]
    };
    let push_media_attr = |parts: &mut Vec<String>, (key, attr): (&str, &str)| {
        let Some(value) = attrs.get(attr) else {
            return;
        };
        if let Some(string) = value.as_str() {
            parts.push(format_kv(key, string));
        } else if let Some(number) = fmt_numeric_attr(value) {
            parts.push(format!("{key}={number}"));
        }
    };
    for &pair in media_keys {
        push_media_attr(&mut parts, pair);
    }
    if is_file {
        maybe_push_local_id(attrs, &mut parts, opts);
    }

    if let Some(single) = single.attrs.as_ref() {
        let layout = single.get("layout").and_then(Value::as_str);
        if let Some(layout) = layout.filter(|&layout| layout != "center") {
            parts.push(format_kv("layout", layout));
        }
        if let Some(width) = single.get("width").and_then(fmt_numeric_attr) {
            let key = if is_file { "mediaWidth" } else { "width" };
            parts.push(format!("{key}={width}"));
        }
        for key in ["widthType", "mode"] {
            if let Some(value) = single.get(key).and_then(Value::as_str) {
                parts.push(format_kv(key, value));
            }
        }
    }

    if !is_file {
        maybe_push_local_id(attrs, &mut parts, opts);
        for pair in EXTERNAL_ATTRS {
            push_media_attr(&mut parts, pair);
        }
    }
    for mark in media.marks.iter().flatten() {
        push_mark(mark, &mut parts);
    }
    if let Some(link) = single.marks.iter().flatten().next() {
        parts.push(format_kv(OUTER_LINK, super::link_href(link)));
    }

    if !parts.is_empty() {
        output.push_str(&format!("{{{}}}", parts.join(" ")));
    }
    output.push('\n');
}

/// Writes the keys of one mark of a `media`.
fn push_mark(mark: &AdfMark, parts: &mut Vec<String>) {
    match mark.mark_type.as_str() {
        "link" => parts.push(format_kv(LINK, super::link_href(mark))),
        "annotation" => super::collect_bracketed_attr(mark, parts),
        _ => super::push_border_mark_attrs(std::slice::from_ref(mark), parts),
    }
}

// ── mediaInline ─────────────────────────────────────────────────────

/// The attributes of `:media-inline`, besides `localId`, in the order they are
/// written.
const INLINE_ATTRS: [&str; 9] = [
    "type",
    "id",
    "collection",
    "occurrenceKey",
    "url",
    "alt",
    "width",
    "height",
    "data",
];

/// What a `:media-inline` reads ([`parse_media_inline`]).
pub(super) const MEDIA_INLINE_READS: AttrsRead = AttrsRead::keys(
    "inline media",
    &[
        "type",
        "id",
        "collection",
        "occurrenceKey",
        "url",
        "alt",
        "width",
        "height",
        "data",
        "localId",
    ],
);

/// Reads the `mediaInline` that a `:media-inline` directive describes, or
/// `None` for one whose `data` is not JSON.
pub(super) fn parse_media_inline(attrs: Option<&Attrs>) -> Option<AdfNode> {
    let mut node = Map::new();
    for key in INLINE_ATTRS.into_iter().chain(["localId"]) {
        let Some(value) = attrs.and_then(|a| a.get(key)) else {
            continue;
        };
        let value = if is_dimension(key) {
            parse_numeric_attr(value).unwrap_or_else(|| json!(value))
        } else if key == "data" {
            serde_json::from_str(value).ok()?
        } else {
            json!(value)
        };
        node.insert(key.to_string(), value);
    }
    Some(AdfNode::media_inline(Value::Object(node)))
}

/// Writes a `mediaInline` as a `:media-inline` directive.
///
/// Returns `false`, writing nothing, for one the directive cannot hold.
pub(super) fn render_media_inline(
    node: &AdfNode,
    output: &mut String,
    opts: &RenderOptions,
) -> bool {
    let Some(attrs) = node.attrs.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let writable = attrs.iter().all(|(key, value)| match key.as_str() {
        "data" => !value.is_null(),
        key if is_dimension(key) => value.is_number(),
        key => {
            is_editor_attr(key)
                || (INLINE_ATTRS.contains(&key) || key == "localId") && value.is_string()
        }
    });
    if !writable || node.content.is_some() || !is_bare(node) {
        return false;
    }
    let mut parts = Vec::new();
    for key in INLINE_ATTRS {
        let Some(value) = attrs.get(key) else {
            continue;
        };
        if key == "data" {
            // Only a double-quoted value can have its delimiters escaped
            // between the brackets and emphasis of its line.
            parts.push(format_quoted(key, &value.to_string()));
        } else if let Some(string) = value.as_str() {
            parts.push(format_kv(key, string));
        } else if let Some(number) = fmt_numeric_attr(value) {
            parts.push(format!("{key}={number}"));
        }
    }
    if let Some(attrs) = node.attrs.as_ref() {
        maybe_push_local_id(attrs, &mut parts, opts);
    }
    output.push_str(&format!(":media-inline[]{{{}}}", parts.join(" ")));
    true
}

#[cfg(test)]
#[allow(clippy::unwrap_used)] // Tests unwrap the documents they convert.
mod tests {
    use super::*;

    /// Each key the table of a file or an external image lists, but `type`
    /// and `id`, which say which it is, changes the image, so the table lists
    /// only keys it reads (rust-works/jiraiya#411).
    #[test]
    fn each_key_an_image_lists_is_read() {
        use crate::atlassian::convert::markdown_to_adf;
        let images: [(&str, &str, &AttrsRead); 2] = [
            ("![a]()", "type=file id=i", &FILE_IMAGE_READS),
            (
                "![a](https://example.com/a.png)",
                "type=external",
                &EXTERNAL_IMAGE_READS,
            ),
        ];
        for (image, kind, read) in images {
            for &name in read
                .names
                .iter()
                .filter(|&&name| !matches!(name, "type" | "id"))
            {
                // A type needs the comment it is the type of.
                let base = match name {
                    "annotation-type" => format!("{kind} annotation-id=x"),
                    _ => kind.to_string(),
                };
                let without = markdown_to_adf(&format!("{image}{{{base}}}")).unwrap();
                let md = format!("{image}{{{base} {name}=1}}");
                let (with, warnings) = warnings::collect_sync(|| markdown_to_adf(&md));
                assert_ne!(with.unwrap(), without, "{md}");
                assert!(warnings.is_empty(), "{md}: {warnings:?}");
            }
        }
    }

    /// What a `:media-inline` reads, for its warnings, is what
    /// [`parse_media_inline`] reads (rust-works/jiraiya#402).
    #[test]
    fn inline_media_reads_its_attributes_and_local_id() {
        let mut names = INLINE_ATTRS.to_vec();
        names.push("localId");
        assert_eq!(MEDIA_INLINE_READS.names, names);
    }

    /// The nodes of every paragraph, heading and task item of `md`.
    fn inline_nodes(md: &str) -> Vec<AdfNode> {
        fn walk(node: &AdfNode, out: &mut Vec<AdfNode>) {
            if matches!(
                node.node_type.as_str(),
                "paragraph" | "heading" | "taskItem"
            ) {
                out.extend(node.content.iter().flatten().cloned());
            }
            for child in node.content.iter().flatten() {
                walk(child, out);
            }
        }
        let doc = crate::atlassian::convert::markdown_to_adf(md).unwrap();
        let mut out = Vec::new();
        for node in &doc.content {
            walk(node, &mut out);
        }
        out
    }

    fn inline_media(md: &str) -> Vec<AdfNode> {
        inline_nodes(md)
            .into_iter()
            .filter(|node| node.node_type == "mediaInline")
            .collect()
    }

    /// A file image that shares its line is inline media wherever it is, not
    /// `!`, a link with no address and the braces as text
    /// (rust-works/jiraiya#947).
    #[test]
    fn a_file_image_among_text_is_inline_media() {
        const IMAGE: &str = "![a](){type=file id=abc collection=c}";
        for md in [
            "text IMG more",
            "IMG more",
            "text IMG",
            "IMGIMG",
            "## IMG",
            "- text IMG",
            "- IMG text",
            "1. text IMG",
            "- [ ] IMG",
            "> text IMG",
            ":::panel{type=info}\ntext IMG\n:::",
            "| IMG |\n| --- |\n| x |",
            "| h |\n| --- |\n| IMG |",
            "**bold IMG text**",
        ] {
            let md = md.replace("IMG", IMAGE);
            let (media, warnings) = warnings::collect_sync(|| inline_media(&md));
            assert_eq!(media.len(), md.matches(IMAGE).count(), "{md}");
            for node in media {
                assert_eq!(
                    node.attrs.unwrap(),
                    json!({"type": "image", "id": "abc", "collection": "c", "alt": "a"}),
                    "{md}"
                );
                assert_eq!(node.marks, None, "{md}");
            }
            assert!(
                matches!(warnings.as_slice(), [one] if one.starts_with("The image \"a\" is not on a line of its own")),
                "{md}: {warnings:?}"
            );
        }
    }

    #[test]
    fn a_file_image_on_its_own_line_stays_a_block() {
        for md in [
            "![a](){type=file id=abc collection=c}",
            "- ![a](){type=file id=abc collection=c}",
            "> ![a](){type=file id=abc collection=c}",
        ] {
            let (media, warnings) = warnings::collect_sync(|| inline_media(md));
            assert!(media.is_empty(), "{md}: {media:?}");
            assert!(warnings.is_empty(), "{md}: {warnings:?}");
        }
    }

    #[test]
    fn inline_media_keeps_its_size_and_marks_and_says_what_it_drops() {
        let md = "a ![](){id=abc collection=c occurrenceKey=k width=40 height=24 localId=l1 \
                  layout=wide mediaWidth=50 widthType=pixel mediaLink=https://example.com/m \
                  annotation-id=n1 border-color=#ff0000} b";
        let (media, warnings) = warnings::collect_sync(|| inline_media(md));
        let [node] = media.as_slice() else {
            panic!("{media:?}");
        };
        assert_eq!(
            node.attrs.as_ref().unwrap(),
            &json!({"type": "image", "id": "abc", "collection": "c", "occurrenceKey": "k",
                    "width": 40, "height": 24, "localId": "l1"})
        );
        let marks: Vec<&str> = node
            .marks
            .iter()
            .flatten()
            .map(|mark| mark.mark_type.as_str())
            .collect();
        assert_eq!(marks, ["annotation", "border", "link"]);
        assert!(
            warnings
                .iter()
                .any(|w| w.starts_with("An image with no alt text")
                    && w.ends_with("they are dropped: `layout`, `mediaWidth`, `widthType`")),
            "{warnings:?}"
        );

        // The layout an image has when none is written is nothing to lose.
        let (_, warnings) = warnings::collect_sync(|| {
            inline_media("a ![](){type=file id=abc collection=c layout=center}")
        });
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_link_or_comment_around_an_inline_image_goes_on_it() {
        for (md, mark) in [
            (
                "see [![a](){type=file id=abc collection=c}](https://example.com)",
                "link",
            ),
            (
                "see ![a](){type=file id=abc collection=c link=https://example.com}",
                "link",
            ),
            (
                "see [![a](){type=file id=abc collection=c}]{annotation-id=n1}",
                "annotation",
            ),
        ] {
            let media = inline_media(md);
            let [node] = media.as_slice() else {
                panic!("{md}: {media:?}");
            };
            let marks: Vec<&str> = node
                .marks
                .iter()
                .flatten()
                .map(|m| m.mark_type.as_str())
                .collect();
            assert_eq!(marks, [mark], "{md}");
        }
    }

    /// One that nothing embedded stays a link to its address, with everything
    /// written after it kept as text, and a warning: an external
    /// `mediaInline` would lose some of it, and neither product stores one.
    #[test]
    fn an_attachment_image_among_text_that_nothing_embeds_stays_a_link() {
        let md = "see ![a](attachment:x \"T\"){width=3 link=page annotation-id=c} here";
        let (nodes, warnings) = warnings::collect_sync(|| inline_nodes(md));
        assert!(
            nodes.iter().all(|node| node.node_type == "text"),
            "{nodes:?}"
        );
        let text: String = nodes
            .iter()
            .filter_map(|node| node.text.as_deref())
            .collect();
        assert_eq!(text, "see a{width=3 link=page annotation-id=c} here");
        let link = serde_json::to_value(&nodes[1].marks).unwrap();
        assert_eq!(
            link,
            json!([{"type": "link", "attrs": {"href": "attachment:x", "title": "T"}}])
        );
        assert!(
            matches!(warnings.as_slice(), [one] if one.starts_with("`attachment:x` is not embedded here")),
            "{warnings:?}"
        );
    }

    /// A stray `![` in running text is text: it does not take the link or the
    /// image after it for its own.
    #[test]
    fn a_stray_image_opener_takes_nothing_after_it() {
        let nodes = inline_nodes("Wow![ see [docs](attachment:x) ok");
        assert!(
            nodes.iter().all(|node| node.node_type == "text"),
            "{nodes:?}"
        );
        assert!(
            nodes
                .iter()
                .any(|node| node.text.as_deref() == Some("docs")),
            "{nodes:?}"
        );

        let nodes = inline_nodes("Note![1 then ![a](){type=file id=x collection=}");
        assert_eq!(nodes.len(), 2, "{nodes:?}");
        assert_eq!(nodes[0].text.as_deref(), Some("Note![1 then "));
        assert_eq!(nodes[1].attrs.as_ref().unwrap()["alt"], "a");
    }

    #[test]
    fn a_media_link_that_gives_way_to_a_link_is_named() {
        let (_, warnings) = warnings::collect_sync(|| {
            inline_media("a ![](){id=1 collection= link=https://a mediaLink=https://b}")
        });
        assert!(
            warnings
                .iter()
                .any(|w| w.ends_with("they are dropped: `mediaLink`")),
            "{warnings:?}"
        );
        // The same address twice loses nothing.
        let (_, warnings) = warnings::collect_sync(|| {
            inline_media("a ![](){id=1 collection= link=https://a mediaLink=https://a}")
        });
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    /// A caption holds no image, so one there is its alt text, with a warning,
    /// rather than inline media that makes the whole document invalid.
    #[test]
    fn an_image_in_a_caption_is_its_alt_text() {
        use crate::atlassian::adf_validated::ValidatedAdfDocument;
        use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
        const BLOCK: &str = "![b](){type=file id=y collection=}";
        for (caption, text) in [
            ("see ![a_1](){type=file id=y collection=}", "see a_1"),
            ("![a](){type=file id=y collection=}", "a"),
            ("![a](attachment:x.png){width=3}", "a"),
            ("see ![a](img/x.png) there", "see a there"),
            ("**![a](attachment:x.png)**", "a"),
            ("[![a](){type=file id=y collection=}](https://e.com)", "a"),
            ("x ![](attachment:x.png)", "x "),
            ("[see ![a](img/x.png)](https://e.com)", "see a"),
            // A link is kept where the image was all it showed.
            (
                "[![](x.png)](https://e.com/important)",
                "https://e.com/important",
            ),
            ("[![](){type=file id=y}](https://e.com)", "https://e.com"),
            (
                "see [![](attachment:x.png)](https://e.com) now",
                "see https://e.com now",
            ),
            ("[![](x.png)![](y.png)](https://e.com)", "https://e.com"),
            ("[[![](x.png)]{underline}](https://e.com)", "https://e.com"),
            // So is the link of the image itself.
            ("![](){type=file id=y link=https://e.com}", "https://e.com"),
            ("![a](x.png){mediaLink=https://e.com}", "a"),
        ] {
            let md = format!("{BLOCK}\n:::caption\n{caption}\n:::\n");
            let (doc, warnings) = warnings::collect_sync(|| markdown_to_adf(&md).unwrap());
            ValidatedAdfDocument::try_new(doc.clone()).unwrap();
            let single = &doc.content[0].content.as_ref().unwrap()[1];
            let held: String = single
                .content
                .iter()
                .flatten()
                .filter_map(|node| node.text.as_deref())
                .collect();
            assert_eq!(held, text, "{md}");
            if caption.contains("https://") {
                let linked = single.content.iter().flatten().any(|node| {
                    serde_json::to_value(&node.marks).unwrap()[0]["attrs"]["href"]
                        .as_str()
                        .is_some_and(|href| href.starts_with("https://e.com"))
                });
                assert!(linked, "{md}: {single:?}");
            }
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("a caption cannot hold an image")),
                "{md}: {warnings:?}"
            );
            assert!(
                !warnings.iter().any(|w| w.contains("on a line of its own")),
                "{md}: {warnings:?}"
            );
            let read = adf_to_markdown(&doc).unwrap();
            assert_eq!(markdown_to_adf(&read).unwrap(), doc, "{read}");
        }
    }

    /// Text in a caption that only looks like an image is left alone.
    #[test]
    fn a_caption_keeps_what_is_not_an_image() {
        for caption in [
            "`![a](x.png)`",
            "\\![a](x.png)",
            "![a](https://example.com/a.png) c",
            "Wow![ see",
            // A directive's text is not read as markdown.
            ":mention[![a](x.png)]{id=1}",
            ":placeholder[![a](){type=file id=y}]",
            ":status[![a](attachment:x.png)]{color=green}",
        ] {
            let md = format!("![b](){{type=file id=y collection=}}\n:::caption\n{caption}\n:::\n");
            let (_, warnings) =
                warnings::collect_sync(|| crate::atlassian::convert::markdown_to_adf(&md).unwrap());
            assert!(warnings.is_empty(), "{md}: {warnings:?}");
        }
    }

    #[test]
    fn an_image_with_another_address_among_text_is_still_a_link() {
        for url in ["https://example.com/a.png", "a.png"] {
            let md = format!("see ![a]({url}) here");
            assert!(inline_media(&md).is_empty(), "{md}");
        }
    }

    /// What was written reads back as `:media-inline`, which writes the same
    /// document; and text that looks like such an image, such as what earlier
    /// versions wrote for one, is escaped, so that it reads back unchanged.
    #[test]
    fn inline_images_and_text_like_them_round_trip() {
        use crate::atlassian::convert::{adf_to_markdown, markdown_to_adf};
        let written = markdown_to_adf(
            "a ![x](){type=file id=abc collection=c} b\n\n| ![x](){type=file id=abc collection=} |\n| --- |\n",
        )
        .unwrap();
        let read = adf_to_markdown(&written).unwrap();
        assert!(read.contains(":media-inline[]{type=image id=abc"), "{read}");
        assert_eq!(markdown_to_adf(&read).unwrap(), written, "{read}");

        for (href, rest) in [("", "{type=file id=abc collection=}"), ("", "{id=abc}")] {
            let junk = AdfNode::paragraph(vec![
                AdfNode::text("text !"),
                AdfNode::text_with_marks("a", vec![AdfMark::link(href)]),
                AdfNode::text(rest),
            ]);
            let doc = crate::atlassian::adf::AdfDocument {
                content: vec![junk],
                ..crate::atlassian::adf::AdfDocument::new()
            };
            let read = adf_to_markdown(&doc).unwrap();
            assert!(read.starts_with("text \\!"), "{read}");
            assert_eq!(markdown_to_adf(&read).unwrap(), doc, "{read}");
        }
    }
}
