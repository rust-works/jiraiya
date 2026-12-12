//! Schema-driven ADF → JFM → ADF round trips.
//!
//! `jfm_round_trip_test.rs` round-trips documents its author thought of. This
//! file builds documents from the vendored ADF schema itself, so that the
//! claim "every node in the schema round-trips" is checked against the schema
//! and not against a list kept beside it.
//!
//! A generator walks each node type's content model (`content_model`), its
//! attribute schema (`attr_schema`) and its mark allow-lists, and produces
//! documents the validator accepts. Every node type is reached through the
//! shortest chain of ancestors from `doc`, so a failure names the node type
//! that caused it, and a second pass builds free-form documents from the root
//! to catch interactions between node types.
//!
//! Coverage is asserted, not assumed: the run fails if a node type, a
//! parent-and-child pair or a mark the schema allows was never generated.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use jiraiya::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use jiraiya::atlassian::adf_attr_schema::{attr_schema, AttrPresence, AttrSchema, AttrType};
use jiraiya::atlassian::adf_compare::same_document;
use jiraiya::atlassian::adf_mark_schema::{
    allowed_block_marks, allowed_inline_marks, allowed_inline_node_marks, mark_attr_schema,
};
use jiraiya::atlassian::adf_schema::{
    content_model, generated::UPSTREAM_ENTRIES, validate_document, ContentTerm, Quantifier,
};
use jiraiya::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use jiraiya::atlassian::warnings;
use serde_json::{json, Map, Value};

// ── Randomness ──────────────────────────────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

/// Fragments that are meaningful to JFM, Markdown or the directive syntax, or
/// that are awkward for another reason.
const FRAGMENTS: &[&str] = &[
    "a",
    "word",
    "Z",
    "x y",
    "*",
    "**",
    "_",
    "__",
    "`",
    "``",
    "~~",
    "[",
    "]",
    "(",
    ")",
    "![",
    "](",
    "\\",
    "#",
    "# ",
    "- ",
    "1. ",
    "> ",
    ">",
    ":",
    "::",
    ":::",
    ":name[",
    "{",
    "}",
    "{a=b}",
    "|",
    "<",
    ">",
    "&",
    "&amp;",
    "<b>",
    "---",
    "=",
    "+",
    "$",
    "%",
    "@",
    "!",
    "\"",
    "'",
    " ",
    "  ",
    "é",
    "日本語",
    "😀",
    "\u{a0}",
    "\u{200b}",
    "http://x.test/a_b_c",
    "a_b_c",
    "2*3*4",
];

fn text_value(rng: &mut Rng) -> String {
    let parts = 1 + rng.below(3);
    let mut out = String::new();
    for _ in 0..parts {
        out.push_str(rng.pick(FRAGMENTS));
    }
    if out.is_empty() {
        out.push('a');
    }
    out
}

// ── Schema walking ──────────────────────────────────────────────────

/// Every node type the schema names, as a parent or as a child.
fn node_types() -> BTreeSet<&'static str> {
    let mut all = BTreeSet::new();
    for (parent, children) in UPSTREAM_ENTRIES {
        all.insert(*parent);
        all.extend(children.iter().copied());
    }
    all.retain(|t| !t.starts_with("unsupported"));
    all
}

fn terms(node_type: &str) -> &'static [ContentTerm] {
    content_model(node_type).unwrap_or(&[])
}

fn min_count(q: &Quantifier) -> usize {
    match *q {
        Quantifier::ZeroOrOne | Quantifier::ZeroOrMore => 0,
        Quantifier::OneOrMore => 1,
        Quantifier::Exactly(n) | Quantifier::Range(n, _) => n,
    }
}

fn max_count(q: &Quantifier) -> usize {
    match *q {
        Quantifier::ZeroOrOne => 1,
        Quantifier::ZeroOrMore | Quantifier::OneOrMore => 2,
        Quantifier::Exactly(n) => n,
        Quantifier::Range(_, hi) => hi.min(3),
    }
}

const INFINITE: usize = usize::MAX / 2;

/// The least depth of descendants a node of each type needs to be valid.
fn heights(types: &BTreeSet<&'static str>) -> BTreeMap<&'static str, usize> {
    let mut h: BTreeMap<&'static str, usize> = types
        .iter()
        .map(|t| {
            let required = terms(t).iter().any(|term| min_count(&term.quant) > 0);
            (*t, if required { INFINITE } else { 0 })
        })
        .collect();
    loop {
        let mut changed = false;
        for t in types {
            let mut need = 0;
            let mut any_required = false;
            for term in terms(t) {
                if min_count(&term.quant) == 0 {
                    continue;
                }
                any_required = true;
                let best = term
                    .atoms
                    .iter()
                    .map(|a| h.get(a).copied().unwrap_or(INFINITE))
                    .min()
                    .unwrap_or(INFINITE);
                need = need.max(best);
            }
            if any_required {
                let value = if need >= INFINITE { INFINITE } else { need + 1 };
                if h[t] != value && value < h[t] {
                    h.insert(*t, value);
                    changed = true;
                }
            }
        }
        if !changed {
            return h;
        }
    }
}

/// For each node type, the parents that can hold it, per the content models.
fn parents_of(types: &BTreeSet<&'static str>) -> BTreeMap<&'static str, Vec<&'static str>> {
    let mut map: BTreeMap<&'static str, Vec<&'static str>> = BTreeMap::new();
    for parent in types {
        for term in terms(parent) {
            for atom in term.atoms {
                if types.contains(atom) {
                    map.entry(*atom).or_default().push(*parent);
                }
            }
        }
    }
    for list in map.values_mut() {
        list.sort_unstable();
        list.dedup();
    }
    map
}

/// The shortest chains of node types from `doc` down to each type, as the
/// list of ancestors outermost first (not including the type itself).
fn shortest_chains(
    types: &BTreeSet<&'static str>,
) -> BTreeMap<&'static str, Vec<Vec<&'static str>>> {
    let parents = parents_of(types);
    let mut depth: BTreeMap<&'static str, usize> = BTreeMap::new();
    depth.insert("doc", 0);
    let mut queue = VecDeque::from(["doc"]);
    while let Some(t) = queue.pop_front() {
        for term in terms(t) {
            for atom in term.atoms {
                if types.contains(atom) && !depth.contains_key(atom) {
                    depth.insert(*atom, depth[t] + 1);
                    queue.push_back(*atom);
                }
            }
        }
    }
    let mut chains: BTreeMap<&'static str, Vec<Vec<&'static str>>> = BTreeMap::new();
    for (t, d) in &depth {
        let mut paths = vec![vec![*t]];
        for _ in 0..*d {
            let mut next = Vec::new();
            for path in &paths {
                for p in parents.get(path[0]).into_iter().flatten() {
                    if depth.get(p).is_some_and(|pd| *pd + 1 == depth[path[0]]) {
                        let mut longer = vec![*p];
                        longer.extend(path.iter().copied());
                        next.push(longer);
                    }
                }
            }
            paths = next;
        }
        let ancestors: Vec<Vec<&'static str>> = paths
            .into_iter()
            .map(|p| p[..p.len() - 1].to_vec())
            .collect();
        chains.insert(*t, ancestors);
    }
    chains
}

// ── Attribute values ────────────────────────────────────────────────

fn number_choices(lo: f64, hi: f64) -> Vec<Value> {
    let hi = hi.min(lo + 1000.0);
    let mid = f64::midpoint(lo, hi).floor();
    let mut out = vec![json!(lo as i64), json!(hi as i64), json!(mid as i64)];
    if hi - lo >= 1.0 {
        out.push(json!(lo + 0.5));
    }
    out
}

fn attr_value(ty: &AttrType, rng: &mut Rng) -> Value {
    match ty {
        AttrType::Enum(values) => json!(rng.pick(values)),
        AttrType::StatusColor => json!(rng.pick(&["neutral", "red", "#a1b2c3"])),
        AttrType::IntRange(lo, hi) => {
            let hi = (*hi).min(lo.saturating_add(1000));
            json!(*rng.pick(&[*lo, hi, lo + (hi - lo) / 2]))
        }
        AttrType::NumRange(lo, hi) => rng.pick(&number_choices(*lo, *hi)).clone(),
        AttrType::CondNumRange { when_false, .. } => rng
            .pick(&number_choices(when_false.0, when_false.1))
            .clone(),
        AttrType::Bool => json!(rng.chance(2)),
        AttrType::String | AttrType::NonEmptyString => json!(text_value(rng)),
        AttrType::HexColor => json!(rng.pick(&["#000000", "#abcdef", "#0a1b2c"])),
        AttrType::Url => json!(rng.pick(&[
            "https://example.com/",
            "https://example.com/a_b/(c)?x=1&y=2#frag",
            "http://example.com/a%20b",
        ])),
        AttrType::Object => json!({ "key": text_value(rng) }),
        AttrType::Free => match rng.below(4) {
            0 => json!(text_value(rng)),
            1 => json!(rng.below(100)),
            2 => json!({ "k": text_value(rng) }),
            _ => json!(rng.chance(2)),
        },
    }
}

fn attrs_from(schema: &AttrSchema, rng: &mut Rng) -> Option<Value> {
    let mut map = Map::new();
    for (name, ty, presence) in schema.fields {
        if *presence == AttrPresence::Required || rng.chance(2) {
            // Atlassian requires a URL where jiraiya's schema accepts any
            // string; a link to `" <b>"` is not one.
            let url_field = matches!(*name, "href" | "url") && *ty == AttrType::String;
            let value = if url_field {
                attr_value(&AttrType::Url, rng)
            } else {
                attr_value(ty, rng)
            };
            map.insert((*name).to_string(), value);
        }
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

fn random_mark(mark_type: &str, rng: &mut Rng) -> AdfMark {
    AdfMark {
        mark_type: mark_type.to_string(),
        attrs: mark_attr_schema(mark_type).and_then(|s| attrs_from(s, rng)),
        extra: serde_json::Map::new(),
    }
}

fn marks_from(allowed: &[&str], rng: &mut Rng) -> Option<Vec<AdfMark>> {
    let mut marks: Vec<AdfMark> = Vec::new();
    for m in allowed {
        if rng.chance(4) && !marks.iter().any(|x| x.mark_type == *m) {
            marks.push(random_mark(m, rng));
        }
    }
    (!marks.is_empty()).then_some(marks)
}

/// Attributes Atlassian's published schema requires and jiraiya's own schema
/// relaxes, so that it can accept what Confluence and Jira send. A document
/// that lacks them cannot come from Atlassian, so the round trip is not
/// asked of it: without these the generator builds `placeholder`s with no
/// text, which have no spelling in JFM, and task items with no state.
fn realistic(node_type: &str, attrs: Option<Value>, rng: &mut Rng) -> Option<Value> {
    let need: &[&str] = match node_type {
        "placeholder" => &["text"],
        "mediaSingle" => &["layout"],
        "taskList" | "decisionList" => &["localId"],
        "taskItem" | "blockTaskItem" | "decisionItem" => &["localId", "state"],
        _ => &[],
    };
    let mut map = match attrs {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    if node_type == "placeholder" {
        // jiraiya has no attribute schema for it at all.
        map.entry("text").or_insert_with(|| json!(text_value(rng)));
    }
    if let Some(schema) = attr_schema(node_type) {
        for key in need {
            if !map.contains_key(*key) {
                if let Some((_, ty, _)) = schema.fields.iter().find(|(name, _, _)| name == key) {
                    map.insert((*key).to_string(), attr_value(ty, rng));
                }
            }
        }
        if node_type == "media"
            && map.get("type") == Some(&json!("external"))
            && !map.contains_key("url")
        {
            map.insert("url".to_string(), json!("https://example.com/i.png"));
        }
    }
    (!map.is_empty()).then_some(Value::Object(map))
}

// ── Generating nodes ────────────────────────────────────────────────

struct Generator {
    rng: Rng,
    heights: BTreeMap<&'static str, usize>,
}

impl Generator {
    fn text(&mut self, parent: &str) -> AdfNode {
        let mut node = AdfNode::text(&text_value(&mut self.rng));
        if let Some(allowed) = allowed_inline_marks(parent) {
            node.marks = marks_from(allowed, &mut self.rng);
        }
        node
    }

    /// A node of `node_type` with at most `budget` levels of descendants.
    /// `forced`, when given, is placed as a child in the first term that
    /// accepts it.
    fn node(&mut self, node_type: &str, budget: usize, forced: Option<AdfNode>) -> AdfNode {
        if node_type == "text" {
            return self.text("paragraph");
        }
        let mut node = AdfNode {
            node_type: node_type.to_string(),
            attrs: realistic(
                node_type,
                attr_schema(node_type).and_then(|s| attrs_from(s, &mut self.rng)),
                &mut self.rng,
            ),
            content: None,
            text: None,
            marks: None,
            local_id: None,
            parameters: None,
            extra: serde_json::Map::new(),
        };
        if let Some(allowed) =
            allowed_block_marks(node_type).or_else(|| allowed_inline_node_marks(node_type))
        {
            node.marks = marks_from(allowed, &mut self.rng);
        }
        let mut forced = forced;
        let mut children: Vec<AdfNode> = Vec::new();
        for term in terms(node_type) {
            let viable: Vec<&'static str> = term
                .atoms
                .iter()
                .copied()
                .filter(|a| self.heights.get(a).is_some_and(|h| *h < budget.max(1)))
                .filter(|a| !a.starts_with("unsupported"))
                .collect();
            let low = min_count(&term.quant);
            let high = max_count(&term.quant);
            let mut count = if budget == 0 || viable.is_empty() {
                low
            } else {
                low + self.rng.below(high - low + 1)
            };
            let mut placed_here = false;
            if let Some(f) = &forced {
                if term.atoms.contains(&f.node_type.as_str()) {
                    count = count.max(1);
                    placed_here = true;
                }
            }
            for i in 0..count {
                if i == 0 && placed_here {
                    children.push(forced.take().unwrap());
                    continue;
                }
                let pool: Vec<&'static str> = if viable.is_empty() {
                    // A required child the budget cannot afford: take the
                    // cheapest, which is the smallest valid document.
                    let mut all: Vec<&'static str> = term.atoms.to_vec();
                    all.sort_by_key(|a| self.heights.get(a).copied().unwrap_or(INFINITE));
                    all.truncate(1);
                    all
                } else {
                    viable.clone()
                };
                let atom = *self.rng.pick(&pool);
                let child = if atom == "text" {
                    self.text(node_type)
                } else {
                    self.node(atom, budget.saturating_sub(1), None)
                };
                children.push(child);
            }
        }
        // Atlassian requires a cell to hold at least one block; jiraiya's
        // content model allows none.
        if children.is_empty() && matches!(node_type, "tableCell" | "tableHeader") {
            children.push(self.node("paragraph", 0, None));
        }
        node.content = (!children.is_empty()).then(|| merge_text(children));
        node
    }

    /// A document reaching `target` through `ancestors`, outermost first.
    fn through(
        &mut self,
        ancestors: &[&'static str],
        target: &str,
        budget: usize,
        forced: Option<AdfNode>,
    ) -> AdfDocument {
        let mut node = self.node(target, budget, forced);
        for ancestor in ancestors.iter().skip(1).rev() {
            node = self.node(ancestor, 1, Some(node));
        }
        let mut doc = AdfDocument::new();
        doc.content = if target == "doc" {
            node.content.unwrap_or_default()
        } else {
            let root = self.node("doc", 1, Some(node));
            root.content.unwrap_or_default()
        };
        doc
    }

    fn free(&mut self, budget: usize) -> AdfDocument {
        let root = self.node("doc", budget, None);
        let mut doc = AdfDocument::new();
        doc.content = root.content.unwrap_or_default();
        doc
    }
}

/// Adjacent text with the same marks is one node in ADF as read; two are a
/// different spelling of the same text.
fn merge_text(nodes: Vec<AdfNode>) -> Vec<AdfNode> {
    let mut out: Vec<AdfNode> = Vec::new();
    for node in nodes {
        if let Some(last) = out.last_mut() {
            if last.node_type == "text" && node.node_type == "text" && last.marks == node.marks {
                last.text = Some(format!(
                    "{}{}",
                    last.text.as_deref().unwrap_or(""),
                    node.text.as_deref().unwrap_or("")
                ));
                continue;
            }
        }
        out.push(node);
    }
    out
}

// ── Checking ────────────────────────────────────────────────────────

/// What differs between two values, as short signatures with indexes removed,
/// so that failures that are the same kind of change group together.
fn signatures(expected: &Value, got: &Value, path: &str, out: &mut BTreeSet<String>) {
    match (expected, got) {
        (Value::Object(a), Value::Object(b)) => {
            let here = a
                .get("type")
                .and_then(Value::as_str)
                .map_or_else(|| path.to_string(), str::to_string);
            let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for key in keys {
                let sub = format!("{here}.{key}");
                match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => signatures(x, y, &sub, out),
                    (Some(_), None) => {
                        out.insert(format!("dropped {sub}"));
                    }
                    (None, Some(y)) => {
                        let shape = match y {
                            Value::String(s) if s.is_empty() => "\"\"".to_string(),
                            Value::Object(o) if o.is_empty() => "{}".to_string(),
                            Value::Array(a) if a.is_empty() => "[]".to_string(),
                            Value::Array(_) => "[..]".to_string(),
                            _ => "..".to_string(),
                        };
                        out.insert(format!("added {sub} = {shape}"));
                    }
                    (None, None) => {}
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() == b.len() {
                for (x, y) in a.iter().zip(b) {
                    signatures(x, y, path, out);
                }
            } else {
                let kinds = |v: &[Value]| {
                    v.iter()
                        .map(|n| {
                            n.get("type")
                                .and_then(Value::as_str)
                                .unwrap_or("?")
                                .to_string()
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                };
                out.insert(format!(
                    "{path}: children [{}] became [{}]",
                    kinds(a),
                    kinds(b)
                ));
            }
        }
        (x, y) if x == y => {}
        (Value::String(x), Value::String(y)) if x.eq_ignore_ascii_case(y) => {
            out.insert(format!("case changed {path}"));
        }
        _ => {
            out.insert(format!("changed {path}"));
        }
    }
}

/// Renders and re-parses `doc`, returning a description of any difference and
/// its signatures.
fn round_trip_difference(doc: &AdfDocument) -> Option<(String, BTreeSet<String>, bool)> {
    let ((jfm, parsed), warned) = warnings::collect_sync(|| {
        let jfm = adf_to_markdown(doc).unwrap();
        let parsed = markdown_to_adf(&jfm);
        (jfm, parsed)
    });
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(err) => {
            let sig = format!(
                "parse error: {}",
                err.to_string().chars().take(60).collect::<String>()
            );
            return Some((
                format!("JFM:\n{jfm}\nfailed to parse: {err}"),
                BTreeSet::from([sig]),
                true,
            ));
        }
    };
    if !warned.is_empty() {
        let sig = format!(
            "warned: {}",
            format!("{:?}", warned[0])
                .chars()
                .take(70)
                .collect::<String>()
        );
        return Some((
            format!("JFM:\n{jfm}\nwarned: {warned:?}"),
            BTreeSet::from([sig]),
            true,
        ));
    }
    if parsed == *doc {
        return None;
    }
    let expected = serde_json::to_value(doc).unwrap();
    let got = serde_json::to_value(&parsed).unwrap();
    let mut sigs = BTreeSet::new();
    signatures(&expected, &got, "", &mut sigs);
    // What an unchanged write sets aside is not a change (`adf_compare`).
    let changed = !same_document(Some(&expected), Some(&got));
    Some((
        format!("JFM:\n{jfm}\nexpected: {expected}\n     got: {got}"),
        sigs,
        changed,
    ))
}

#[derive(Default)]
struct Coverage {
    nodes: BTreeSet<String>,
    pairs: BTreeSet<(String, String)>,
    marks: BTreeSet<(String, String)>,
}

impl Coverage {
    fn record(&mut self, node: &AdfNode) {
        self.nodes.insert(node.node_type.clone());
        for mark in node.marks.iter().flatten() {
            self.marks
                .insert((node.node_type.clone(), mark.mark_type.clone()));
        }
        for child in node.content.iter().flatten() {
            self.pairs
                .insert((node.node_type.clone(), child.node_type.clone()));
            self.record(child);
        }
    }

    fn record_doc(&mut self, doc: &AdfDocument) {
        self.nodes.insert("doc".to_string());
        for child in &doc.content {
            self.pairs
                .insert(("doc".to_string(), child.node_type.clone()));
            self.record(child);
        }
    }
}

/// One document that did not come back as it went in.
struct Record {
    root: String,
    doc: AdfDocument,
    detail: String,
    signatures: BTreeSet<String>,
    /// False when `adf_compare::same_document` takes the two to hold the same
    /// content: what an unchanged write sets aside.
    changed: bool,
}

#[derive(Default)]
struct Outcome {
    generated: usize,
    invalid: usize,
    identical: usize,
}

/// Fixed, so that a run is the same every time. `ROUND_TRIP_SEED=n` explores
/// other documents; a failure it finds is a bug, or a missing known loss.
fn seed() -> u64 {
    std::env::var("ROUND_TRIP_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(0x5eed_c0de_1234_5678, |n| {
            n.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1
        })
}

const PER_TYPE: usize = 400;
const PER_PAIR: usize = 12;
const FREE_DOCS: usize = 6000;

// ── Fields the crate does not model ─────────────────────────────────

/// How many documents with one thing added to a node or mark of each type
/// are checked: enough to meet the node in several parents. Documents that are
/// JFM throughout are counted apart from those that hold JSON already, where
/// the addition may lie inside the JSON and so test nothing.
const INJECTED_PER_KIND: usize = 30;

/// Something Atlassian might add to ADF later, which JFM has no syntax for.
#[derive(Clone, Copy, Debug)]
enum Injection {
    /// An attribute the schema does not list.
    Attr,
    /// A field of the node beside its `attrs`.
    Key,
    /// A top-level `localId` on a node that does not take one there.
    LocalId,
    /// An attribute of a mark.
    MarkAttr,
    /// A field of a mark beside its `attrs`.
    MarkKey,
}

const INJECTIONS: [Injection; 5] = [
    Injection::Attr,
    Injection::Key,
    Injection::LocalId,
    Injection::MarkAttr,
    Injection::MarkKey,
];

/// Where in a document something can be added: a node by the indexes of its
/// ancestors, and for a mark, its index in the node's marks.
fn slots(nodes: &[AdfNode], path: &mut Vec<usize>, out: &mut Vec<(Vec<usize>, Option<usize>)>) {
    for (i, node) in nodes.iter().enumerate() {
        path.push(i);
        out.push((path.clone(), None));
        for m in 0..node.marks.as_ref().map_or(0, Vec::len) {
            out.push((path.clone(), Some(m)));
        }
        slots(node.content.as_deref().unwrap_or(&[]), path, out);
        path.pop();
    }
}

fn node_at<'a>(doc: &'a mut AdfDocument, path: &[usize]) -> &'a mut AdfNode {
    let mut node = &mut doc.content[path[0]];
    for i in &path[1..] {
        node = &mut node.content.as_mut().unwrap()[*i];
    }
    node
}

/// `doc` with `what` added at one place, and the type of the node or mark it
/// is added to, or `None` where it cannot be added there.
fn inject(
    doc: &AdfDocument,
    what: Injection,
    slot: &(Vec<usize>, Option<usize>),
) -> Option<(AdfDocument, String)> {
    let mut doc = doc.clone();
    let node = node_at(&mut doc, &slot.0);
    // An expand's own top-level `localId` is read back among its attributes,
    // where the API takes it (`render_block_node_separated`).
    if matches!(what, Injection::LocalId) && node.node_type.ends_with("xpand") {
        return None;
    }
    let name = match (what, slot.1) {
        (Injection::Attr | Injection::Key | Injection::LocalId, None) => node.node_type.clone(),
        (Injection::MarkAttr | Injection::MarkKey, Some(m)) => {
            node.marks.as_ref().unwrap()[m].mark_type.clone()
        }
        _ => return None,
    };
    match (what, slot.1) {
        (Injection::Attr, _) => {
            let attrs = node.attrs.get_or_insert_with(|| json!({}));
            attrs
                .as_object_mut()?
                .insert("futureAttr".into(), json!("keep"));
        }
        (Injection::Key, _) => {
            node.extra.insert("futureKey".into(), json!("keep"));
        }
        (Injection::LocalId, _) => {
            // Nowhere to write it, on a node of any type but an expand.
            node.local_id = Some("future-id".into());
        }
        (Injection::MarkAttr, Some(m)) => {
            let mark = &mut node.marks.as_mut().unwrap()[m];
            let attrs = mark.attrs.get_or_insert_with(|| json!({}));
            attrs
                .as_object_mut()?
                .insert("futureAttr".into(), json!("keep"));
        }
        (Injection::MarkKey, Some(m)) => {
            node.marks.as_mut().unwrap()[m]
                .extra
                .insert("futureKey".into(), json!("keep"));
        }
        (Injection::MarkAttr | Injection::MarkKey, None) => return None,
    }
    Some((doc, format!("{what:?} {name}")))
}

struct Run {
    by_type: BTreeMap<String, Outcome>,
    records: Vec<Record>,
    /// How many documents of each kind of injection were checked, by whether
    /// the document was JFM throughout before it.
    injected: BTreeMap<(String, bool), usize>,
    /// Those that came back with the addition lost or changed.
    lost: Vec<Record>,
    coverage: Coverage,
    unreachable: Vec<&'static str>,
}

fn run() -> Run {
    let types = node_types();
    let chains = shortest_chains(&types);
    let mut generator = Generator {
        rng: Rng(seed()),
        heights: heights(&types),
    };
    let mut by_type: BTreeMap<String, Outcome> = BTreeMap::new();
    let mut records = Vec::new();
    let mut injected: BTreeMap<(String, bool), usize> = BTreeMap::new();
    let mut lost: Vec<Record> = Vec::new();
    let mut coverage = Coverage::default();
    let mut unreachable = Vec::new();

    let mut check = |root: &str, doc: AdfDocument, outcome: &mut Outcome, cov: &mut Coverage| {
        if !validate_document(&doc).is_empty() {
            outcome.invalid += 1;
            return;
        }
        outcome.generated += 1;
        cov.record_doc(&doc);
        match round_trip_difference(&doc) {
            None => {
                outcome.identical += 1;
                // The same document with one thing added somewhere.
                let all_jfm = !adf_to_markdown(&doc).unwrap().contains("adf-unsupported");
                let mut all = Vec::new();
                slots(&doc.content, &mut Vec::new(), &mut all);
                for slot in &all {
                    for what in INJECTIONS {
                        let Some((changed, name)) = inject(&doc, what, slot) else {
                            continue;
                        };
                        let count = injected.entry((name.clone(), all_jfm)).or_default();
                        if *count >= INJECTED_PER_KIND {
                            continue;
                        }
                        *count += 1;
                        if let Some((detail, signatures, true)) = round_trip_difference(&changed) {
                            lost.push(Record {
                                root: name,
                                doc: changed,
                                detail,
                                signatures,
                                changed: true,
                            });
                        }
                    }
                }
            }
            Some((detail, signatures, changed)) => records.push(Record {
                root: root.to_string(),
                doc: doc.clone(),
                detail,
                signatures,
                changed,
            }),
        }
    };

    for target in &types {
        let Some(paths) = chains.get(target) else {
            unreachable.push(*target);
            continue;
        };
        let outcome = by_type.entry((*target).to_string()).or_default();
        for _ in 0..PER_TYPE {
            let path = generator.rng.pick(paths).clone();
            let budget = generator.rng.below(4);
            let doc = generator.through(&path, target, budget, None);
            check(target, doc, outcome, &mut coverage);
        }
    }
    // Every parent-and-child pair the content models allow, so that coverage
    // of them does not depend on the random walk reaching each.
    let outcome = by_type.entry("(pairs)".to_string()).or_default();
    for parent in &types {
        let Some(paths) = chains.get(parent) else {
            continue;
        };
        for term in terms(parent) {
            for atom in term.atoms.iter().filter(|a| !a.starts_with("unsupported")) {
                for _ in 0..PER_PAIR {
                    let path = generator.rng.pick(paths).clone();
                    let child = if *atom == "text" {
                        generator.text(parent)
                    } else {
                        let budget = generator.rng.below(3);
                        generator.node(atom, budget, None)
                    };
                    let doc = generator.through(&path, parent, 1, Some(child));
                    check("(pairs)", doc, outcome, &mut coverage);
                }
            }
        }
    }
    let outcome = by_type.entry("(free-form)".to_string()).or_default();
    for _ in 0..FREE_DOCS {
        let budget = 2 + generator.rng.below(4);
        let doc = generator.free(budget);
        check("(free-form)", doc, outcome, &mut coverage);
    }
    Run {
        by_type,
        records,
        injected,
        lost,
        coverage,
        unreachable,
    }
}

/// Differences that change content, as signatures with the kinds of change
/// that an unchanged write sets aside taken out, each with the number of
/// documents showing it and the smallest of them.
fn residual(run: &Run) -> Vec<(String, usize, String)> {
    let benign: BTreeSet<&String> = run
        .records
        .iter()
        .filter(|r| !r.changed)
        .flat_map(|r| r.signatures.iter())
        .collect();
    let mut found: BTreeMap<String, (usize, String)> = BTreeMap::new();
    for record in run.records.iter().filter(|r| r.changed) {
        let mut sigs: Vec<&String> = record
            .signatures
            .iter()
            .filter(|s| !benign.contains(s))
            .collect();
        if sigs.is_empty() {
            sigs = record.signatures.iter().collect();
        }
        for sig in sigs {
            let entry = found
                .entry(sig.clone())
                .or_insert((0, record.detail.clone()));
            entry.0 += 1;
            if record.detail.len() < entry.1.len() {
                entry.1 = record.detail.clone();
            }
        }
    }
    let mut ranked: Vec<_> = found.into_iter().map(|(s, (n, e))| (s, n, e)).collect();
    ranked.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    ranked
}

/// Losses that are understood, not accepted: a document holding the shape
/// does not come back as it went in. Each is a bug to fix, and fixing one
/// means removing its entry, which the test below insists on.
///
/// Documents with one of these shapes are not examined for any other loss.
/// A description of a shape of document, and whether a document has it.
type Shape = (&'static str, fn(&AdfDocument) -> bool);

const KNOWN_LOSSES: &[Shape] = &[];

fn known_loss(doc: &AdfDocument) -> Option<usize> {
    KNOWN_LOSSES.iter().position(|(_, shape)| shape(doc))
}

fn print_report(run: &Run) {
    let changed = |t: &str| {
        run.records
            .iter()
            .filter(|r| r.changed && r.root == t)
            .count()
    };
    let normalised = |t: &str| {
        run.records
            .iter()
            .filter(|r| !r.changed && r.root == t)
            .count()
    };
    println!(
        "\n{:<28}{:>10}{:>9}{:>10}{:>12}{:>9}",
        "root type", "generated", "invalid", "identical", "normalised", "CHANGED"
    );
    for (t, o) in &run.by_type {
        println!(
            "{t:<28}{:>10}{:>9}{:>10}{:>12}{:>9}",
            o.generated,
            o.invalid,
            o.identical,
            normalised(t),
            changed(t)
        );
    }
    let ranked = residual(run);
    println!("\n{} content-changing signatures", ranked.len());
    for (sig, n, _) in &ranked {
        println!("{n:>6}  {sig}");
    }
    if std::env::var("ROUND_TRIP_EXAMPLES").is_ok() {
        for (i, (sig, n, example)) in ranked.iter().enumerate() {
            println!("\n##### {i} ({n}) {sig}\n{example}");
        }
    }
}

/// Every node type, parent-and-child pair and mark the schema allows is
/// generated, and no document that does so comes back different in content,
/// beyond the known losses. "Content" is what `adf_compare::same_document`
/// compares: what an unchanged write sets aside is not a change.
///
/// `ROUND_TRIP_REPORT=1 cargo test --test jfm_schema_round_trip_test --
/// --nocapture` prints every difference by kind.
#[test]
fn every_schema_node_round_trips() {
    let run = run();
    if std::env::var("ROUND_TRIP_REPORT").is_ok() || std::env::var("ROUND_TRIP_EXAMPLES").is_ok() {
        print_report(&run);
    }
    let types = node_types();

    assert!(
        run.unreachable.is_empty(),
        "unreachable: {:?}",
        run.unreachable
    );
    let never: Vec<_> = types
        .iter()
        .filter(|t| !run.coverage.nodes.contains(**t))
        .collect();
    assert!(never.is_empty(), "node types never generated: {never:?}");
    let mut missing_pairs = Vec::new();
    for parent in &types {
        for term in terms(parent) {
            for atom in term.atoms.iter().filter(|a| !a.starts_with("unsupported")) {
                if !run
                    .coverage
                    .pairs
                    .contains(&((*parent).to_string(), (*atom).to_string()))
                {
                    missing_pairs.push(format!("{parent} > {atom}"));
                }
            }
        }
    }
    assert!(
        missing_pairs.is_empty(),
        "parent-and-child pairs never generated: {missing_pairs:?}"
    );

    let unexplained: Vec<&Record> = run
        .records
        .iter()
        .filter(|r| r.changed && known_loss(&r.doc).is_none())
        .collect();
    let shown: Vec<String> = unexplained
        .iter()
        .take(3)
        .map(|r| format!("[{}]\n{}", r.root, r.detail))
        .collect();
    assert!(
        unexplained.is_empty(),
        "{} documents changed in content on a round trip:\n\n{}",
        unexplained.len(),
        shown.join("\n\n")
    );

    for (i, (what, _)) in KNOWN_LOSSES.iter().enumerate() {
        assert!(
            run.records
                .iter()
                .any(|r| r.changed && known_loss(&r.doc) == Some(i)),
            "no document shows the known loss any more, so remove it from \
             KNOWN_LOSSES: {what}"
        );
    }
}

/// A node or mark that holds something the crate does not model, which
/// Atlassian may add to ADF later, comes back holding it: JFM has nowhere to
/// write it, so the node is preserved as JSON, and ordinary content is not.
/// Every node type the schema names is checked with an attribute the schema
/// does not list, a field beside its attributes and a top-level `localId`,
/// and every mark with an attribute and a field.
///
/// Only documents that come back identical are used, so what fails here is the
/// one addition.
#[test]
fn unknown_attributes_and_fields_survive_on_every_node_and_mark() {
    let run = run();
    let types = node_types();
    let injected = |name: &str, all_jfm| run.injected.contains_key(&(name.to_string(), all_jfm));
    // What JFM writes of itself is added to where it is written as JFM.
    for t in [
        "paragraph",
        "heading",
        "blockquote",
        "bulletList",
        "orderedList",
        "listItem",
        "taskList",
        "taskItem",
        "decisionList",
        "decisionItem",
        "expand",
        "status",
        "text",
    ] {
        assert!(
            injected(&format!("Attr {t}"), true),
            "never added to a {t} written as JFM"
        );
    }
    let missing: Vec<String> = types
        .iter()
        .filter(|t| **t != "doc")
        .flat_map(|t| {
            [Injection::Attr, Injection::Key, Injection::LocalId]
                .into_iter()
                .filter(move |what| !(matches!(what, Injection::LocalId) && t.ends_with("xpand")))
                .map(move |what| format!("{what:?} {t}"))
        })
        .filter(|name| !injected(name, false) && !injected(name, true))
        .collect();
    assert!(
        missing.is_empty(),
        "never added to a document that round trips: {missing:?}"
    );
    let marks: BTreeSet<&str> = run
        .coverage
        .marks
        .iter()
        .map(|(_, mark)| mark.as_str())
        .collect();
    for mark in marks {
        for what in [Injection::MarkAttr, Injection::MarkKey] {
            let name = format!("{what:?} {mark}");
            assert!(
                injected(&name, false) || injected(&name, true),
                "never added: {name}"
            );
        }
    }
    let shown: Vec<String> = run
        .lost
        .iter()
        .take(3)
        .map(|r| format!("[{}]\n{}", r.root, r.detail))
        .collect();
    let kinds: BTreeSet<&str> = run.lost.iter().map(|r| r.root.as_str()).collect();
    assert!(
        run.lost.is_empty(),
        "{} documents lost what was added to them, for {kinds:?}:\n\n{}",
        run.lost.len(),
        shown.join("\n\n")
    );
}
