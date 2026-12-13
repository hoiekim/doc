//! Port of the parser half of `src/client/common/editor/markdown.ts`:
//! `markdownToDoc` and everything it uses. The MCP connector's write tools
//! (`mcp/tools.rs`) take Markdown and turn it into a document with this, so
//! a page an agent writes is the page the web app makes of the same Markdown
//! when it is pasted or imported.
//!
//! The tree is the one the TypeScript builds, key order included;
//! `tests/markdown.rs` holds it to fixtures the original wrote. How the port
//! follows JavaScript:
//!
//! - Lines are Rust strings and are matched with the `regex` crate. The
//!   patterns are the original ones, copied verbatim and read by `js_regex`,
//!   which spells out what JavaScript means by `\s`, `\S`, `\w`, `\d` and
//!   `.` (no line terminator), and by the `i` flag (ASCII letters only, as
//!   without the `u` flag). Every pattern here works on whole lines, where
//!   only ASCII lengths reach the output, so UTF-16 and code points agree.
//!   `HR` has a back reference, which the crate lacks; it is tried for each
//!   of its three characters instead.
//! - Inline text is parsed as UTF-16 code units, the way the original indexes
//!   it, with the patterns written out by hand; that keeps `toLowerCase`
//!   (which can lengthen a string) and every slice exactly where they fall in
//!   JavaScript. Lone surrogates ride in carriers (`jsutil`).
//! - `INLINE_HTML[tag]` also finds the names every JavaScript object
//!   inherits (`<constructor>`, `<__proto__>`, …), and the original then puts
//!   a function or an empty object among the marks, a document the editor
//!   cannot hold. Here those tags are text.
//!
//! What the original does not have, because a browser parsing one paste has
//! no need for it: the nesting of blocks and inline marks is limited to
//! `MAX_DEPTH`, the scanning to `MAX_WORK` units, the document built to
//! `MAX_OUTPUT` nodes and marks and the lines copied for nested blocks to
//! `MAX_COPIED` bytes, so a hostile input answers an error instead of
//! exhausting the stack, the processor or the memory (a few patterns of
//! the original scan the rest of the text from every position, and a table
//! row of a few characters can stand for hundreds of empty cells). Input in
//! which no limit is reached is parsed exactly as the original parses it.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::doc_schema::schema;
use super::model::node_type;
use super::steps::add_to_mark_set;
use crate::jsutil::{from_utf16_units, is_js_whitespace, js_json, js_trim, utf16_units};

/// Levels of blocks inside blocks and of marks inside marks. Stored documents
/// are limited to 46 levels (`content.rs`), so a deeper parse could not be
/// saved anyway.
pub const MAX_DEPTH: usize = 64;

/// UTF-16 units the parser may scan in all, about a second of work.
pub const MAX_WORK: u64 = 50_000_000;

/// Nodes and marks the parser may build in all. Each costs one to two
/// kilobytes as JSON values here, and several more once the page's routes
/// and live editing session take the document in; at this limit a whole
/// write, conversion and route together, peaks around 25 MB of the server's
/// memory (`tests/markdown_memory.rs` measures conversion,
/// `src/api-tests/mcp-write-memory.test.ts` a running server). A long page,
/// every paragraph and run of formatting counted, makes a few thousand;
/// longer text is written in parts.
pub const MAX_OUTPUT: u64 = 3_000;

/// Bytes of lines the parser may hold for blocks inside blocks, in all. Each
/// block that holds others (a quote, a callout, `<details>`, a list item, a
/// footnote) parses a copy of its lines, kept while its inner blocks are
/// parsed, so a body nested many levels deep is held once for every level.
/// A line also costs its `String`, counted as 32 bytes.
pub const MAX_COPIED: u64 = 8_000_000;
const LINE_COST: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    TooDeep,
    TooComplex,
    TooLarge,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::TooDeep => write!(f, "the Markdown is nested more than {MAX_DEPTH} levels deep"),
            ParseError::TooComplex => write!(f, "the Markdown is too complex to convert"),
            ParseError::TooLarge => write!(f, "the Markdown makes a page too large to convert"),
        }
    }
}

type Parsed<T> = Result<T, ParseError>;

// ---------------------------------------------------------------------------
// JavaScript regular expressions

/// The class `\s` of JavaScript, without its brackets.
const JS_SPACE: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// A JavaScript regular expression (without the `u` flag) for the `regex`
/// crate. Back references are not supported.
fn js_regex(source: &str, ignore_case: bool) -> Regex {
    let mut out = String::new();
    let mut chars = source.chars().peekable();
    let mut in_class = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                let escaped = chars.next().expect("a complete escape");
                match escaped {
                    's' if in_class => out.push_str(JS_SPACE),
                    's' => out.push_str(&format!("[{JS_SPACE}]")),
                    // Inside a class this is a nested class, which the crate unites.
                    'S' => out.push_str(&format!("[^{JS_SPACE}]")),
                    'w' if in_class => out.push_str("A-Za-z0-9_"),
                    'w' => out.push_str("[A-Za-z0-9_]"),
                    'd' if in_class => out.push_str("0-9"),
                    'd' => out.push_str("[0-9]"),
                    'n' | 't' | 'r' => {
                        out.push('\\');
                        out.push(escaped);
                    }
                    '/' => out.push('/'),
                    other if other.is_ascii_punctuation() => {
                        out.push('\\');
                        out.push(other);
                    }
                    other => panic!("unsupported escape \\{other}"),
                }
            }
            '[' if !in_class => {
                in_class = true;
                out.push('[');
                if chars.peek() == Some(&'^') {
                    out.push(chars.next().unwrap_or('^'));
                }
            }
            ']' if in_class => {
                in_class = false;
                out.push(']');
            }
            // Class set operators of the crate, plain characters in JavaScript.
            '[' | '&' | '~' if in_class => {
                out.push('\\');
                out.push(c);
            }
            '.' if !in_class => out.push_str(r"[^\n\r\x{2028}\x{2029}]"),
            c if ignore_case && !in_class && c.is_ascii_alphabetic() => {
                out.push('[');
                out.push(c.to_ascii_lowercase());
                out.push(c.to_ascii_uppercase());
                out.push(']');
            }
            c => out.push(c),
        }
    }
    Regex::new(&out).unwrap_or_else(|error| panic!("pattern {source}: {error}"))
}

macro_rules! js_re {
    ($source:expr) => {
        js_re!($source, false)
    };
    ($source:expr, $ignore_case:expr) => {{
        static RE: OnceLock<Regex> = OnceLock::new();
        RE.get_or_init(|| js_regex($source, $ignore_case))
    }};
}

fn fence() -> &'static Regex {
    js_re!(r"^ {0,3}(`{3,}|~{3,})\s*([\w+#.-]*)[^`]*$")
}
fn atx() -> &'static Regex {
    js_re!(r"^ {0,3}(#{1,6})(?:[ \t]+(.*?))?(?:[ \t]+#+)?[ \t]*$")
}
fn quote() -> &'static Regex {
    js_re!(r"^ {0,3}> ?(.*)$")
}
fn list() -> &'static Regex {
    js_re!(r"^( {0,3})([-*+]|\d{1,9}[.)])(?:([ \t]+)(.*))?$")
}
fn table_sep() -> &'static Regex {
    js_re!(r"^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$")
}
fn footdef() -> &'static Regex {
    js_re!(r"^\[\^([^\]]+)\]:\s?(.*)$")
}
fn callout_open() -> &'static Regex {
    js_re!(r"^:::(\w+)?\s*$")
}
fn callout_close() -> &'static Regex {
    js_re!(r"^:::\s*$")
}
fn math_fence() -> &'static Regex {
    js_re!(r"^\s*\$\$\s*$")
}

/// `HR`: `/^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$/`.
fn is_hr(line: &str) -> bool {
    fn each(c: char) -> &'static Regex {
        match c {
            '-' => js_re!(r"^ {0,3}-(?:[ \t]*-){2,}[ \t]*$"),
            '*' => js_re!(r"^ {0,3}\*(?:[ \t]*\*){2,}[ \t]*$"),
            _ => js_re!(r"^ {0,3}_(?:[ \t]*_){2,}[ \t]*$"),
        }
    }
    ['-', '*', '_'].iter().any(|c| each(*c).is_match(line))
}

fn starts_block(line: &str) -> bool {
    fence().is_match(line)
        || atx().is_match(line)
        || is_hr(line)
        || quote().is_match(line)
        || js_re!(r"^ {0,3}([-*+]|1[.)])[ \t]+\S").is_match(line)
        || callout_open().is_match(line)
        || math_fence().is_match(line)
}

/// The leading spaces of a line (`/^ */`).
fn lead(line: &str) -> usize {
    line.bytes().take_while(|b| *b == b' ').count()
}

fn blank(line: &str) -> bool {
    js_trim(line).is_empty()
}

fn group<'a>(captures: &regex::Captures<'a>, index: usize) -> Option<&'a str> {
    captures.get(index).map(|m| m.as_str())
}

// ---------------------------------------------------------------------------
// Nodes

thread_local! {
    /// Nodes and marks built by the conversion running on this thread, which
    /// `markdown_to_doc` starts at zero and `Parser::spend` holds to
    /// `MAX_OUTPUT`. The free functions below build every node, so they count
    /// here rather than each taking the parser.
    static BUILT: Cell<u64> = const { Cell::new(0) };
}

fn built(units: usize) {
    BUILT.with(|built| built.set(built.get() + units as u64));
}

fn node(ty: &str, attrs: Option<Value>, content: Vec<Value>) -> Value {
    built(1);
    let s = schema();
    let mut out = Map::new();
    out.insert("type".into(), Value::String(ty.into()));
    if let Some(merged) = s.attrs(ty, attrs.as_ref()) {
        out.insert("attrs".into(), merged);
    }
    if !s.is_leaf(ty) {
        out.insert("content".into(), Value::Array(content));
    }
    Value::Object(out)
}

fn leaf(ty: &str, attrs: Value) -> Value {
    node(ty, Some(attrs), Vec::new())
}

fn paragraph() -> Value {
    node("paragraph", None, Vec::new())
}

fn mark(ty: &str, attrs: Option<Value>) -> Value {
    built(1);
    match schema().mark_attrs(ty, attrs.as_ref()) {
        Some(merged) => json!({ "type": ty, "attrs": merged }),
        None => json!({ "type": ty }),
    }
}

fn text(t: String, marks: Vec<Value>) -> Value {
    built(1 + marks.len());
    if marks.is_empty() {
        json!({ "type": "text", "text": t })
    } else {
        json!({ "type": "text", "text": t, "marks": marks })
    }
}

fn hard_break() -> Value {
    built(1);
    json!({ "type": "hardBreak" })
}

/// The nodes and marks in `value`, as `built` counts them.
fn count_built(value: &Value) -> usize {
    let marks = value.get("marks").and_then(Value::as_array).map_or(0, Vec::len);
    let content = value.get("content").and_then(Value::as_array).map_or(0, |nodes| nodes.iter().map(count_built).sum());
    1 + marks + content
}

fn text_of(node: &Value) -> &str {
    node.get("text").and_then(Value::as_str).unwrap_or("")
}

fn with_text(node: &Value, t: String) -> Value {
    let mut copy = node.clone();
    copy["text"] = Value::String(t);
    copy
}

// ---------------------------------------------------------------------------
// The parser

#[derive(Default)]
struct Notes {
    footnotes: HashMap<String, Vec<Value>>,
    order: Vec<String>,
    /// Each label's number, its first place in `order` counted from 1, so a
    /// reference need not search `order` (which made many references take
    /// time growing with the square of their number).
    numbers: HashMap<String, usize>,
}

impl Notes {
    fn push(&mut self, label: String) {
        self.numbers.entry(label.clone()).or_insert(self.order.len() + 1);
        self.order.push(label);
    }

    /// A reference's number: its label's, numbered now if the label is new.
    fn number(&mut self, label: &str) -> usize {
        if !self.footnotes.contains_key(label) && !self.numbers.contains_key(label) {
            self.push(label.to_string());
        }
        self.numbers.get(label).copied().unwrap_or(0)
    }
}

struct Parser {
    depth: usize,
    work: u64,
    copied: u64,
}

impl Parser {
    fn enter(&mut self) -> Parsed<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(ParseError::TooDeep);
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn spend(&mut self, units: usize) -> Parsed<()> {
        self.work += units as u64 + 1;
        if self.work > MAX_WORK {
            return Err(ParseError::TooComplex);
        }
        if BUILT.with(Cell::get) > MAX_OUTPUT {
            return Err(ParseError::TooLarge);
        }
        Ok(())
    }
}

/// `markdownToDoc`.
pub fn markdown_to_doc(markdown: &str) -> Result<Value, ParseError> {
    let mut text = js_re!(r"\r\n?").replace_all(markdown, "\n").replace('\t', "    ");
    if let Some(front) = js_re!(r"^---\n[\s\S]*?\n---\n").find(&text) {
        text = text[front.end()..].to_string();
    }
    let mut notes = Notes::default();
    BUILT.with(|built| built.set(0));
    let mut parser = Parser { depth: 0, work: 0, copied: 0 };
    parser.spend(text.len())?;
    let lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    let mut blocks = parser.parse_blocks(&lines, &mut notes)?;
    if !notes.order.is_empty() {
        // A label listed twice (referenced before it is defined, then
        // defined) shows its footnote twice: every listing but the last takes
        // a copy, counted as built, and the last takes the footnote itself.
        let last: HashMap<&str, usize> = notes.order.iter().enumerate().map(|(i, label)| (label.as_str(), i)).collect();
        let mut footnotes = Vec::with_capacity(notes.order.len());
        for (i, label) in notes.order.iter().enumerate() {
            let content = if last[label.as_str()] == i {
                notes.footnotes.remove(label)
            } else {
                let copy = notes.footnotes.get(label);
                built(copy.map_or(0, |blocks| blocks.iter().map(count_built).sum()));
                parser.spend(0)?;
                copy.cloned()
            };
            footnotes.push(node(
                "footnote",
                Some(json!({ "id": format!("fn:{}", i + 1), "data-id": label })),
                content.unwrap_or_else(|| vec![paragraph()]),
            ));
        }
        blocks.push(node("footnotes", None, footnotes));
    }
    if blocks.is_empty() {
        blocks.push(paragraph());
    }
    parser.spend(0)?;
    Ok(json!({ "type": "doc", "content": blocks }))
}

impl Parser {
    fn parse_blocks(&mut self, lines: &[String], notes: &mut Notes) -> Parsed<Vec<Value>> {
        self.copied += lines.iter().map(|l| (l.len() + LINE_COST) as u64).sum::<u64>();
        if self.copied > MAX_COPIED {
            return Err(ParseError::TooLarge);
        }
        self.enter()?;
        let out = self.blocks(lines, notes);
        self.leave();
        out
    }

    fn blocks(&mut self, lines: &[String], notes: &mut Notes) -> Parsed<Vec<Value>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i].as_str();
            self.spend(line.len())?;
            if blank(line) {
                i += 1;
                continue;
            }

            if let Some(m) = fence().captures(line) {
                let fence_run = group(&m, 1).unwrap_or("");
                let fence_char = fence_run.as_bytes()[0];
                let fence_len = fence_run.len();
                let lang = group(&m, 2).filter(|l| !l.is_empty()).map(|l| Value::String(l.into())).unwrap_or(Value::Null);
                let indent = lead(line);
                let mut body = Vec::new();
                i += 1;
                while i < lines.len() && !closes_fence(&lines[i], fence_char, fence_len) {
                    let l = &lines[i];
                    self.spend(l.len())?;
                    body.push(&l[lead(l).min(indent)..]);
                    i += 1;
                }
                i += 1;
                let code = body.join("\n");
                let content = if code.is_empty() { Vec::new() } else { vec![text(code, Vec::new())] };
                out.push(node("codeBlock", Some(json!({ "language": lang })), content));
                continue;
            }

            if math_fence().is_match(line) {
                let mut body = Vec::new();
                i += 1;
                while i < lines.len() && !math_fence().is_match(&lines[i]) {
                    self.spend(lines[i].len())?;
                    body.push(lines[i].as_str());
                    i += 1;
                }
                i += 1;
                out.push(leaf("mathBlock", json!({ "text": body.join("\n") })));
                continue;
            }
            if let Some(m) = js_re!(r"^\s*\$\$(.+)\$\$\s*$").captures(line) {
                out.push(leaf("mathBlock", json!({ "text": js_trim(group(&m, 1).unwrap_or("")) })));
                i += 1;
                continue;
            }

            if let Some(m) = atx().captures(line) {
                let level = group(&m, 1).map_or(0, str::len);
                let inline = self.parse_inline_str(group(&m, 2).unwrap_or(""), notes)?;
                out.push(node("heading", Some(json!({ "level": level })), inline));
                i += 1;
                continue;
            }

            if is_hr(line) {
                out.push(node("horizontalRule", None, Vec::new()));
                i += 1;
                continue;
            }

            if let Some(m) = callout_open().captures(line) {
                let kind = group(&m, 1).unwrap_or("info").to_string();
                let mut body = Vec::new();
                i += 1;
                let mut depth = 1usize;
                while i < lines.len() {
                    let l = &lines[i];
                    self.spend(l.len())?;
                    let closes = callout_close().is_match(l);
                    if callout_open().is_match(l) && !closes {
                        depth += 1;
                    }
                    if closes {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    body.push(l.clone());
                    i += 1;
                }
                i += 1;
                if kind == "details" {
                    let inner = self.parse_blocks(&body, notes)?;
                    out.push(self.details_node("", inner, false)?);
                } else {
                    let types = ["default", "info", "note", "success", "warning", "danger"];
                    let inner = self.parse_blocks(&body, notes)?;
                    let ty = if types.contains(&kind.as_str()) { kind.as_str() } else { "info" };
                    let inner = if inner.is_empty() { vec![paragraph()] } else { inner };
                    out.push(node("callout", Some(json!({ "type": ty })), inner));
                }
                continue;
            }

            if quote().is_match(line) {
                let mut body = Vec::new();
                while i < lines.len() && !blank(&lines[i]) {
                    let l = &lines[i];
                    self.spend(l.len())?;
                    if let Some(q) = quote().captures(l) {
                        body.push(group(&q, 1).unwrap_or("").to_string());
                    } else if starts_block(l) {
                        break;
                    } else {
                        body.push(l.clone());
                    }
                    i += 1;
                }
                let inner = self.parse_blocks(&body, notes)?;
                let inner = if inner.is_empty() { vec![paragraph()] } else { inner };
                out.push(node("blockquote", None, inner));
                continue;
            }

            if js_re!(r"^\s*<details[\s>]", true).is_match(line) {
                let mut body = Vec::new();
                let mut depth: i64 = 0;
                while i < lines.len() {
                    let l = &lines[i];
                    self.spend(l.len())?;
                    depth += js_re!(r"<details[\s>]", true).find_iter(l).count() as i64;
                    depth -= js_re!(r"<\/details>", true).find_iter(l).count() as i64;
                    body.push(l.as_str());
                    i += 1;
                    if depth <= 0 {
                        break;
                    }
                }
                // The whole text and its edited copies are dropped before the
                // inner blocks are parsed, so only `inner_lines` stays held
                // while deeper levels are.
                let (summary, open, inner_lines) = {
                    let joined = body.join("\n");
                    drop(body);
                    let summary = js_re!(r"<summary>([\s\S]*?)<\/summary>", true)
                        .captures(&joined)
                        .and_then(|m| group(&m, 1).map(str::to_string))
                        .unwrap_or_default();
                    let open = js_re!(r"<details[^>]*\sopen", true).is_match(&joined);
                    let inner = js_re!(r"^\s*<details[^>]*>", true).replace(&joined, "").into_owned();
                    let inner = js_re!(r"<\/details>\s*$", true).replace(&inner, "").into_owned();
                    let inner = js_re!(r"<summary>[\s\S]*?<\/summary>", true).replace(&inner, "").into_owned();
                    let inner_lines: Vec<String> = inner.split('\n').map(str::to_string).collect();
                    (summary, open, inner_lines)
                };
                let blocks = self.parse_blocks(&inner_lines, notes)?;
                drop(inner_lines);
                out.push(self.details_node(js_trim(&summary), blocks, open)?);
                continue;
            }

            if js_re!(r#"^\s*<div data-type="pageBreak"><\/div>\s*$"#).is_match(line) {
                out.push(node("pageBreak", None, Vec::new()));
                i += 1;
                continue;
            }

            if let Some(m) = footdef().captures(line) {
                let label = group(&m, 1).unwrap_or("").to_string();
                let mut body = vec![group(&m, 2).unwrap_or("").to_string()];
                i += 1;
                while i < lines.len() && (lines[i].starts_with("    ") || (blank(&lines[i]) && lines.get(i + 1).is_some_and(|next| next.starts_with("    ")))) {
                    self.spend(lines[i].len())?;
                    body.push(lines[i].strip_prefix("    ").unwrap_or(&lines[i]).to_string());
                    i += 1;
                }
                if !notes.footnotes.contains_key(&label) {
                    notes.push(label.clone());
                }
                let blocks = self.parse_blocks(&body, notes)?;
                notes.footnotes.insert(label, blocks);
                continue;
            }

            if line.contains('|') && i + 1 < lines.len() && table_sep().is_match(&lines[i + 1]) && lines[i + 1].contains('-') {
                let mut rows = vec![split_row(line)];
                i += 2;
                while i < lines.len() && lines[i].contains('|') && !blank(&lines[i]) {
                    self.spend(lines[i].len())?;
                    rows.push(split_row(&lines[i]));
                    i += 1;
                }
                let width = rows[0].len();
                // Three nodes for every cell, most of which may be empty and so
                // cost no scanning: refuse a table that would not fit before
                // building any of it.
                if (width * rows.len() * 3) as u64 > MAX_OUTPUT {
                    return Err(ParseError::TooLarge);
                }
                let mut table_rows = Vec::new();
                for (r, cells) in rows.iter().enumerate() {
                    let mut row = Vec::new();
                    for c in 0..width {
                        let cell = cells.get(c).map_or("", String::as_str);
                        let cell = js_re!(r"<br\s*\/?>", true).replace_all(cell, "\n");
                        let inline = self.parse_inline_str(&cell, notes)?;
                        row.push(node(if r == 0 { "tableHeader" } else { "tableCell" }, None, vec![node("paragraph", None, inline)]));
                        self.spend(0)?;
                    }
                    table_rows.push(node("tableRow", None, row));
                }
                out.push(node("table", None, table_rows));
                continue;
            }

            if let Some(m) = list().captures(line) {
                if m.get(4).is_some() || lines.get(i + 1).is_some_and(|next| !blank(next)) {
                    let (list_node, next) = self.parse_list(lines, i, notes)?;
                    out.push(list_node);
                    i = next;
                    continue;
                }
            }

            if js_re!(r"^ {4,}\S").is_match(line) {
                let mut body: Vec<&str> = Vec::new();
                while i < lines.len() && (lines[i].starts_with("    ") || blank(&lines[i])) {
                    self.spend(lines[i].len())?;
                    body.push(lines[i].strip_prefix("    ").unwrap_or(&lines[i]));
                    i += 1;
                }
                while body.last().is_some_and(|l| blank(l)) {
                    body.pop();
                }
                out.push(node("codeBlock", Some(json!({ "language": null })), vec![text(body.join("\n"), Vec::new())]));
                continue;
            }

            // Paragraph (with setext heading detection).
            let mut para = vec![line];
            i += 1;
            while i < lines.len() && !blank(&lines[i]) && !starts_block(&lines[i]) {
                let l = lines[i].as_str();
                self.spend(l.len())?;
                if js_re!(r"^ {0,3}=+\s*$").is_match(l) || (js_re!(r"^ {0,3}-+\s*$").is_match(l) && !para.is_empty()) {
                    break;
                }
                if l.contains('|') && table_sep().is_match(lines.get(i + 1).map_or("", String::as_str)) {
                    break;
                }
                para.push(l);
                i += 1;
            }
            if i < lines.len() && js_re!(r"^ {0,3}(=+|-+)\s*$").is_match(&lines[i]) {
                let level = if js_trim(&lines[i]).starts_with('=') { 1 } else { 2 };
                let inline = self.parse_inline_str(&para.join(" "), notes)?;
                out.push(node("heading", Some(json!({ "level": level })), inline));
                i += 1;
                continue;
            }
            let joined = para.iter().map(|l| js_re!(r"^ {1,3}").replace(l, "")).collect::<Vec<_>>().join("\n");
            let inline = self.parse_inline_str(&joined, notes)?;
            let (images, rest): (Vec<Value>, Vec<Value>) = inline.into_iter().partition(|n| node_type(n) == "image");
            if rest.iter().any(|n| node_type(n) != "text" || !js_trim(text_of(n)).is_empty()) {
                out.push(node("paragraph", None, trim_nodes(rest)));
            }
            out.extend(images);
        }
        Ok(out)
    }

    fn details_node(&mut self, summary: &str, blocks: Vec<Value>, open: bool) -> Parsed<Value> {
        let mut fresh = Notes::default();
        let summary = self.parse_inline_str(summary, &mut fresh)?;
        let blocks = if blocks.is_empty() { vec![paragraph()] } else { blocks };
        Ok(node(
            "details",
            Some(json!({ "open": open })),
            vec![node("detailsSummary", None, summary), node("detailsContent", None, blocks)],
        ))
    }

    fn parse_list(&mut self, lines: &[String], start: usize, notes: &mut Notes) -> Parsed<(Value, usize)> {
        let first = list().captures(&lines[start]).expect("a list line");
        let first_marker = group(&first, 2).unwrap_or("").to_string();
        let ordered = first_marker.bytes().any(|b| b.is_ascii_digit());
        let bullet = if ordered { first_marker[first_marker.len() - 1..].to_string() } else { first_marker.clone() };
        let mut items: Vec<(Vec<Value>, Option<bool>)> = Vec::new();
        let mut i = start;
        while i < lines.len() {
            let Some(m) = list().captures(&lines[i]) else { break };
            let marker = group(&m, 2).unwrap_or("");
            let is_ordered = marker.bytes().any(|b| b.is_ascii_digit());
            let this_bullet = if ordered { &marker[marker.len() - 1..] } else { marker };
            if is_ordered != ordered || this_bullet != bullet {
                break;
            }
            let indent = group(&m, 1).map_or(0, str::len) + marker.len() + group(&m, 3).unwrap_or(" ").len().min(4);
            let mut body: Vec<String> = vec![group(&m, 4).unwrap_or("").to_string()];
            i += 1;
            while i < lines.len() {
                let l = &lines[i];
                self.spend(l.len())?;
                if blank(l) {
                    if lines.get(i + 1).is_some_and(|next| lead(next) >= indent) {
                        body.push(String::new());
                        i += 1;
                        continue;
                    }
                    break;
                }
                if lead(l) >= indent {
                    body.push(l[indent..].to_string());
                    i += 1;
                    continue;
                }
                if list().is_match(l) || starts_block(l) {
                    break;
                }
                body.push(js_trim(l).to_string());
                i += 1;
            }
            let mut checked = None;
            if let Some(task) = js_re!(r"^\[([ xX])\](?:\s+|$)(.*)$").captures(&body[0]) {
                checked = Some(group(&task, 1) != Some(" "));
                body[0] = group(&task, 2).unwrap_or("").to_string();
            }
            let mut blocks = self.parse_blocks(&body, notes)?;
            if blocks.first().is_none_or(|b| node_type(b) != "paragraph") {
                blocks.insert(0, paragraph());
            }
            items.push((blocks, checked));
            if i < lines.len() && blank(&lines[i]) && lines.get(i + 1).is_some_and(|peek| !peek.is_empty() && list().is_match(peek)) {
                i += 1;
            }
        }
        if items.first().is_some_and(|(_, checked)| checked.is_some()) {
            let task_items = items.into_iter().map(|(blocks, checked)| node("taskItem", Some(json!({ "checked": checked == Some(true) })), blocks)).collect();
            return Ok((node("taskList", None, task_items), i));
        }
        let list_items = items.into_iter().map(|(blocks, _)| node("listItem", None, blocks)).collect();
        if ordered {
            let digits = &first_marker[..first_marker.len() - 1];
            let number: u64 = digits.parse().unwrap_or(0);
            let start_num = if number == 0 { 1 } else { number };
            return Ok((node("orderedList", Some(json!({ "start": start_num })), list_items), i));
        }
        Ok((node("bulletList", None, list_items), i))
    }
}

/// The closing line of a fence: `/^ {0,3}F{n,}\s*$/`.
fn closes_fence(line: &str, fence_char: u8, fence_len: usize) -> bool {
    let spaces = lead(line);
    if spaces > 3 {
        return false;
    }
    let rest = &line[spaces..];
    let run = rest.bytes().take_while(|b| *b == fence_char).count();
    run >= fence_len && rest[run..].chars().all(is_js_whitespace)
}

fn split_row(line: &str) -> Vec<String> {
    let mut t = js_trim(line);
    if let Some(rest) = t.strip_prefix('|') {
        t = rest;
    }
    if t.ends_with('|') && !t.ends_with("\\|") {
        t = &t[..t.len() - 1];
    }
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(js_trim(&cur).to_string());
            cur.clear();
        } else {
            cur.push(c);
        }
    }
    cells.push(js_trim(&cur).to_string());
    cells
}

fn trim_nodes(nodes: Vec<Value>) -> Vec<Value> {
    let mut out = nodes;
    if out.first().is_some_and(|n| node_type(n) == "text") {
        let trimmed = text_of(&out[0]).trim_start_matches(is_js_whitespace).to_string();
        out[0] = with_text(&out[0], trimmed);
    }
    if let Some(last) = out.last_mut() {
        if node_type(last) == "text" {
            let trimmed = text_of(last).trim_end_matches(is_js_whitespace).to_string();
            *last = with_text(last, trimmed);
        }
    }
    merge_text_nodes(out.into_iter().filter(|n| node_type(n) != "text" || !text_of(n).is_empty()).collect())
}

fn marks_json(node: &Value) -> String {
    js_json(node.get("marks").unwrap_or(&Value::Array(Vec::new())))
}

fn merge_text_nodes(nodes: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for n in nodes {
        if let Some(last) = out.last_mut() {
            if node_type(last) == "text" && node_type(&n) == "text" && marks_json(last) == marks_json(&n) {
                let joined = format!("{}{}", text_of(last), text_of(&n));
                *last = with_text(last, joined);
                continue;
            }
        }
        out.push(n);
    }
    out
}

// ---------------------------------------------------------------------------
// Inline, as UTF-16 code units

const BACKSLASH: u16 = b'\\' as u16;
const NEWLINE: u16 = b'\n' as u16;
const BACKTICK: u16 = b'`' as u16;

fn unit(c: u8) -> u16 {
    u16::from(c)
}

/// `/\s/.test(c)` for one code unit.
fn is_space(u: u16) -> bool {
    char::from_u32(u32::from(u)).is_some_and(is_js_whitespace)
}

/// `/\w/.test(c)` for one code unit.
fn is_word(u: u16) -> bool {
    u < 128 && (u as u8).is_ascii_alphanumeric() || u == unit(b'_')
}

fn starts_with(src: &[u16], at: usize, needle: &[u16]) -> bool {
    src.len() >= at + needle.len() && &src[at..at + needle.len()] == needle
}

fn ascii(s: &str) -> Vec<u16> {
    s.bytes().map(u16::from).collect()
}

/// `INLINE_HTML[tag]` for the tags of the original; `None` for any other name.
fn inline_html(tag: &str) -> Option<Value> {
    Some(match tag {
        "u" | "ins" => json!({ "type": "underline" }),
        "sub" => json!({ "type": "subscript" }),
        "sup" => json!({ "type": "superscript" }),
        "mark" => mark("highlight", None),
        "s" | "del" | "strike" => json!({ "type": "strike" }),
        "b" | "strong" => json!({ "type": "bold" }),
        "i" | "em" => json!({ "type": "italic" }),
        "kbd" | "code" => json!({ "type": "code" }),
        _ => return None,
    })
}

fn with_mark(nodes: Vec<Value>, m: &Value) -> Vec<Value> {
    nodes
        .into_iter()
        .map(|mut n| {
            if node_type(&n) == "text" {
                built(1);
                let current: Vec<Value> = n.get("marks").and_then(Value::as_array).cloned().unwrap_or_default();
                n["marks"] = Value::Array(add_to_mark_set(&current, m));
            }
            n
        })
        .collect()
}

/// The text of `src[from..to]`, with `slice`'s clamping.
fn slice(src: &[u16], from: usize, to: usize) -> String {
    let to = to.min(src.len());
    let from = from.min(to);
    from_utf16_units(&src[from..to])
}

/// The run of backticks at `at`.
fn backtick_run(src: &[u16], at: usize) -> usize {
    src[at..].iter().take_while(|u| **u == BACKTICK).count()
}

/// `/^!\[([^\]]*)\]\(\s*<?([^)\s>]+)>?(?:\s+"[^"]*")?\s*\)/` at `at`:
/// the length, the alt text and the source.
fn image_at(src: &[u16], at: usize, cost: &mut usize) -> Option<(usize, String, String)> {
    if !starts_with(src, at, &ascii("![")) {
        return None;
    }
    let mut i = at + 2;
    while i < src.len() && src[i] != unit(b']') {
        i += 1;
    }
    *cost += i - at;
    let alt = slice(src, at + 2, i);
    if !starts_with(src, i, &ascii("](")) {
        return None;
    }
    let (end, target) = target_at(src, i + 2, 1, cost)?;
    Some((end - at, alt, target))
}

/// The part of a link or image after its `(`:
/// `\s*<?([^)\s>]{min,})>?(?:\s+"[^"]*")?\s*\)`. The end and the target.
fn target_at(src: &[u16], from: usize, min: usize, cost: &mut usize) -> Option<(usize, String)> {
    let mut start = from;
    while start < src.len() && is_space(src[start]) {
        start += 1;
    }
    // With the `<` taken first, as the pattern tries it, then without.
    let choices: &[bool] = if src.get(start) == Some(&unit(b'<')) { &[true, false] } else { &[false] };
    for &angle in choices {
        let group_start = if angle { start + 1 } else { start };
        let mut i = group_start;
        while i < src.len() && !(src[i] == unit(b')') || src[i] == unit(b'>') || is_space(src[i])) {
            i += 1;
        }
        *cost += i - from;
        if i - group_start < min {
            continue;
        }
        let target = slice(src, group_start, i);
        if src.get(i) == Some(&unit(b'>')) {
            i += 1;
        }
        if let Some(end) = title_and_close(src, i, cost) {
            return Some((end, target));
        }
    }
    None
}

/// `(?:\s+"[^"]*")?\s*\)` at `from`: the end.
fn title_and_close(src: &[u16], from: usize, cost: &mut usize) -> Option<usize> {
    let close = |mut i: usize| {
        while i < src.len() && is_space(src[i]) {
            i += 1;
        }
        (src.get(i) == Some(&unit(b')'))).then_some(i + 1)
    };
    let mut i = from;
    while i < src.len() && is_space(src[i]) {
        i += 1;
    }
    if i > from && src.get(i) == Some(&unit(b'"')) {
        let mut j = i + 1;
        while j < src.len() && src[j] != unit(b'"') {
            j += 1;
        }
        *cost += j - from;
        if j < src.len() {
            if let Some(end) = close(j + 1) {
                return Some(end);
            }
        }
    }
    close(from)
}

/// `/^\[\^([^\]\s]+)\]/` at `at`: the length and the label.
fn footnote_ref_at(src: &[u16], at: usize, cost: &mut usize) -> Option<(usize, String)> {
    if !starts_with(src, at, &ascii("[^")) {
        return None;
    }
    let mut i = at + 2;
    while i < src.len() && src[i] != unit(b']') && !is_space(src[i]) {
        i += 1;
    }
    *cost += i - at;
    if i == at + 2 || src.get(i) != Some(&unit(b']')) {
        return None;
    }
    Some((i + 1 - at, slice(src, at + 2, i)))
}

/// `/^<((?:https?|mailto):[^>\s]+)>/` at `at`: the length and the address.
fn autolink_at(src: &[u16], at: usize, cost: &mut usize) -> Option<(usize, String)> {
    if src.get(at) != Some(&unit(b'<')) {
        return None;
    }
    let start = at + 1;
    let scheme = ["https:", "http:", "mailto:"].into_iter().find(|s| starts_with(src, start, &ascii(s)))?;
    let mut i = start + scheme.len();
    while i < src.len() && src[i] != unit(b'>') && !is_space(src[i]) {
        i += 1;
    }
    *cost += i - at;
    if i == start + scheme.len() || src.get(i) != Some(&unit(b'>')) {
        return None;
    }
    Some((i + 1 - at, slice(src, start, i)))
}

/// `/^<br\s*\/?>/i` at `at`: the length.
fn br_at(src: &[u16], at: usize, cost: &mut usize) -> Option<usize> {
    if src.get(at) != Some(&unit(b'<')) {
        return None;
    }
    let lower = |i: usize| src.get(i).filter(|u| **u < 128).map(|u| (*u as u8).to_ascii_lowercase());
    if lower(at + 1) != Some(b'b') || lower(at + 2) != Some(b'r') {
        return None;
    }
    let mut i = at + 3;
    while i < src.len() && is_space(src[i]) {
        i += 1;
    }
    *cost += i - at;
    if src.get(i) == Some(&unit(b'/')) {
        i += 1;
    }
    (src.get(i) == Some(&unit(b'>'))).then_some(i + 1 - at)
}

/// `/^<(\w+)>/` at `at`: the length and the name.
fn tag_at(src: &[u16], at: usize, cost: &mut usize) -> Option<(usize, String)> {
    if src.get(at) != Some(&unit(b'<')) {
        return None;
    }
    let mut i = at + 1;
    while i < src.len() && is_word(src[i]) {
        i += 1;
    }
    *cost += i - at;
    if i == at + 1 || src.get(i) != Some(&unit(b'>')) {
        return None;
    }
    Some((i + 1 - at, slice(src, at + 1, i)))
}

/// `URL_RE`, `/^(https?:\/\/|www\.)[^\s<]*[^\s<.,:;"')\]!?]/`, at `at`: the length.
fn url_at(src: &[u16], at: usize, cost: &mut usize) -> Option<usize> {
    let prefix = ["https://", "http://", "www."].into_iter().find(|p| starts_with(src, at, &ascii(p)))?;
    let start = at + prefix.len();
    let mut end = start;
    while end < src.len() && src[end] != unit(b'<') && !is_space(src[end]) {
        end += 1;
    }
    *cost += end - at;
    let trailing = b".,:;\"')]!?";
    (start..end).rev().find(|i| !(src[*i] < 128 && trailing.contains(&(src[*i] as u8)))).map(|last| last + 1 - at)
}

/// `/^ .* $/`: a space at each end, at least two units, no line terminator.
fn padded(code: &[u16]) -> bool {
    code.len() >= 2
        && code[0] == unit(b' ')
        && code[code.len() - 1] == unit(b' ')
        && !code.iter().any(|u| matches!(*u, 0x0A | 0x0D | 0x2028 | 0x2029))
}

impl Parser {
    /// `haystack.indexOf(needle, from)`, counted against the budget.
    fn index_of(&mut self, haystack: &[u16], needle: &[u16], from: usize) -> Parsed<Option<usize>> {
        if from >= haystack.len() || needle.len() > haystack.len() {
            return Ok(None);
        }
        let last = haystack.len() - needle.len();
        let mut i = from;
        while i <= last {
            if haystack[i..i + needle.len()] == *needle {
                self.spend(i - from)?;
                return Ok(Some(i));
            }
            i += 1;
        }
        self.spend(haystack.len() - from)?;
        Ok(None)
    }

    fn parse_inline_str(&mut self, src: &str, notes: &mut Notes) -> Parsed<Vec<Value>> {
        self.parse_inline(&utf16_units(src), notes)
    }

    /// `parseInline`.
    fn parse_inline(&mut self, src: &[u16], notes: &mut Notes) -> Parsed<Vec<Value>> {
        self.enter()?;
        let out = self.inline(src, notes);
        self.leave();
        out
    }

    fn inline(&mut self, src: &[u16], notes: &mut Notes) -> Parsed<Vec<Value>> {
        let mut out: Vec<Value> = Vec::new();
        let mut buf: Vec<u16> = Vec::new();
        // `src.toLowerCase()`, computed once.
        let mut lowered: Option<Vec<u16>> = None;
        let flush = |out: &mut Vec<Value>, buf: &mut Vec<u16>| {
            if !buf.is_empty() {
                out.push(text(from_utf16_units(buf), Vec::new()));
            }
            buf.clear();
        };
        let len = src.len();
        let mut i = 0;
        while i < len {
            self.spend(0)?;
            let c = src[i];

            if c == BACKSLASH && i + 1 < len {
                if src[i + 1] == NEWLINE {
                    flush(&mut out, &mut buf);
                    out.push(hard_break());
                    i += 2;
                    continue;
                }
                if src[i + 1] < 128 && (src[i + 1] as u8).is_ascii_punctuation() {
                    buf.push(src[i + 1]);
                    i += 2;
                    continue;
                }
            }
            if c == NEWLINE {
                flush(&mut out, &mut buf);
                if let Some(last) = out.last_mut() {
                    if node_type(last) == "text" {
                        let trimmed = text_of(last).trim_end_matches(' ').to_string();
                        *last = with_text(last, trimmed);
                    }
                }
                out.push(hard_break());
                i += 1;
                continue;
            }
            if c == BACKTICK {
                let run = backtick_run(src, i);
                let fence = src[i..i + run].to_vec();
                if let Some(close) = self.index_of(src, &fence, i + run)? {
                    if close > 0 {
                        flush(&mut out, &mut buf);
                        let mut code: Vec<u16> = src[i + run..close].iter().map(|u| if *u == NEWLINE { unit(b' ') } else { *u }).collect();
                        if padded(&code) {
                            code = code[1..code.len() - 1].to_vec();
                        }
                        out.push(text(from_utf16_units(&code), vec![json!({ "type": "code" })]));
                        i = close + run;
                        continue;
                    }
                }
                buf.extend_from_slice(&fence);
                i += run;
                continue;
            }
            if c == unit(b'!') {
                let mut cost = 0;
                let found = image_at(src, i, &mut cost);
                self.spend(cost)?;
                if let Some((length, alt, image_src)) = found {
                    flush(&mut out, &mut buf);
                    let alt = if alt.is_empty() { Value::Null } else { Value::String(alt) };
                    out.push(leaf("image", json!({ "src": image_src, "alt": alt })));
                    i += length;
                    continue;
                }
            }
            if c == unit(b'[') {
                let mut cost = 0;
                let found = footnote_ref_at(src, i, &mut cost);
                self.spend(cost)?;
                if let Some((length, label)) = found {
                    flush(&mut out, &mut buf);
                    let n = notes.number(&label);
                    out.push(leaf("footnoteReference", json!({ "data-id": label, "referenceNumber": n.to_string() })));
                    i += length;
                    continue;
                }
                let close = self.match_bracket(src, i)?;
                if let Some(close) = close.filter(|close| *close > 0) {
                    if src.get(close + 1) == Some(&unit(b'(')) {
                        let mut cost = 0;
                        let found = target_at(src, close + 2, 0, &mut cost);
                        self.spend(cost)?;
                        if let Some((end, href)) = found {
                            flush(&mut out, &mut buf);
                            let inner = self.parse_inline(&src[i + 1..close], notes)?;
                            out.extend(with_mark(inner, &mark("link", Some(json!({ "href": href })))));
                            i = end;
                            continue;
                        }
                    }
                }
            }
            if c == unit(b'<') {
                let mut cost = 0;
                let link = autolink_at(src, i, &mut cost);
                let br = br_at(src, i, &mut cost);
                let tag = tag_at(src, i, &mut cost);
                self.spend(cost)?;
                if let Some((length, address)) = link {
                    flush(&mut out, &mut buf);
                    let link = mark("link", Some(json!({ "href": address })));
                    out.push(text(address, vec![link]));
                    i += length;
                    continue;
                }
                if let Some(length) = br {
                    flush(&mut out, &mut buf);
                    out.push(hard_break());
                    i += length;
                    continue;
                }
                if let Some((length, name)) = tag {
                    let tag = name.to_ascii_lowercase();
                    if let Some(tag_mark) = inline_html(&tag) {
                        if lowered.is_none() {
                            self.spend(len)?;
                            lowered = Some(utf16_units(&from_utf16_units(src).to_lowercase()));
                        }
                        let lower = lowered.as_deref().unwrap_or_default();
                        let needle = ascii(&format!("</{tag}>"));
                        if let Some(close) = self.index_of(lower, &needle, i + length)? {
                            if close > 0 {
                                flush(&mut out, &mut buf);
                                let end = close.min(len);
                                let start = (i + length).min(end);
                                let inner = self.parse_inline(&src[start..end], notes)?;
                                out.extend(with_mark(inner, &tag_mark));
                                i = close + tag.len() + 3;
                                continue;
                            }
                        }
                    }
                }
            }
            if buf.last().is_none_or(|u| is_space(*u) || *u == unit(b'(')) {
                let mut cost = 0;
                let found = url_at(src, i, &mut cost);
                self.spend(cost)?;
                if let Some(length) = found {
                    flush(&mut out, &mut buf);
                    let url = slice(src, i, i + length);
                    let href = if url.starts_with("www.") { format!("https://{url}") } else { url.clone() };
                    out.push(text(url, vec![mark("link", Some(json!({ "href": href })))]));
                    i += length;
                    continue;
                }
            }
            if c == unit(b'$') && src.get(i + 1) != Some(&unit(b'$')) && src.get(i + 1).is_some_and(|u| !is_space(*u)) {
                if let Some(close) = self.index_of(src, &[unit(b'$')], i + 1)? {
                    if close > i + 1 && !is_space(src[close - 1]) && !src.get(close + 1).is_some_and(|u| *u < 128 && (*u as u8).is_ascii_digit()) {
                        flush(&mut out, &mut buf);
                        out.push(leaf("mathInline", json!({ "text": slice(src, i + 1, close) })));
                        i = close + 1;
                        continue;
                    }
                }
            }
            let mut matched = false;
            for (delim, delim_mark) in [("**", "bold"), ("__", "bold"), ("~~", "strike"), ("==", "highlight"), ("*", "italic"), ("_", "italic")] {
                let d = ascii(delim);
                if !starts_with(src, i, &d) {
                    continue;
                }
                if src.get(i + d.len()).is_none_or(|u| is_space(*u)) {
                    continue;
                }
                let underscore = delim.starts_with('_');
                if underscore && i > 0 && is_word(src[i - 1]) {
                    continue;
                }
                let Some(close) = self.find_closing(src, i + d.len(), &d)? else { continue };
                if underscore && src.get(close + d.len()).is_some_and(|u| is_word(*u)) {
                    continue;
                }
                flush(&mut out, &mut buf);
                let delim_mark = if delim_mark == "highlight" { mark("highlight", None) } else { json!({ "type": delim_mark }) };
                let inner = self.parse_inline(&src[i + d.len()..close], notes)?;
                out.extend(with_mark(inner, &delim_mark));
                i = close + d.len();
                matched = true;
                break;
            }
            if matched {
                continue;
            }
            buf.push(c);
            i += 1;
        }
        flush(&mut out, &mut buf);
        Ok(merge_text_nodes(out))
    }

    /// `findClosing`.
    fn find_closing(&mut self, src: &[u16], from: usize, delim: &[u16]) -> Parsed<Option<usize>> {
        let mut i = from;
        let mut scanned = 0;
        let result = loop {
            if i >= src.len() {
                break None;
            }
            scanned += 1;
            if src[i] == BACKSLASH {
                i += 2;
                continue;
            }
            if src[i] == BACKTICK {
                let run = backtick_run(src, i);
                let fence = src[i..i + run].to_vec();
                if let Some(close) = self.index_of(src, &fence, i + run)? {
                    if close > 0 {
                        i = close + run;
                        continue;
                    }
                }
            }
            if starts_with(src, i, delim) && i > from && !is_space(src[i - 1]) {
                if delim.len() == 1 && src.get(i + 1) == Some(&delim[0]) && delim[0] != unit(b'~') {
                    i += 2;
                    continue;
                }
                break Some(i);
            }
            i += 1;
        };
        self.spend(scanned)?;
        Ok(result)
    }

    /// `matchBracket`.
    fn match_bracket(&mut self, src: &[u16], open: usize) -> Parsed<Option<usize>> {
        let mut depth = 0i64;
        let mut i = open;
        let mut result = None;
        while i < src.len() {
            if src[i] == BACKSLASH {
                i += 2;
                continue;
            }
            if src[i] == unit(b'[') {
                depth += 1;
            } else if src[i] == unit(b']') {
                depth -= 1;
                if depth == 0 {
                    result = Some(i);
                    break;
                }
            }
            i += 1;
        }
        self.spend(i - open)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(md: &str) -> Value {
        markdown_to_doc(md).expect("parses")
    }

    #[test]
    fn js_regex_spells_out_javascript_classes() {
        let re = js_regex(r"^\s+$", false);
        assert!(re.is_match("\u{feff}\u{a0}\u{2028}"));
        assert!(!re.is_match("\u{85}"));
        let dot = js_regex(r"^.$", false);
        assert!(dot.is_match("é"));
        assert!(!dot.is_match("\u{2028}"));
        let word = js_regex(r"^\w$", false);
        assert!(!word.is_match("é"));
        let ci = js_regex(r"^<details>$", true);
        assert!(ci.is_match("<DeTaIlS>"));
        // Without the `u` flag only ASCII letters fold: not the long s or the Kelvin sign.
        assert!(!js_regex(r"^s$", true).is_match("\u{17f}"));
        assert!(!js_regex(r"^k$", true).is_match("\u{212a}"));
    }

    #[test]
    fn paragraphs_marks_and_links() {
        assert_eq!(
            parse("Hello **bold** [link](https://x.y)"),
            json!({ "type": "doc", "content": [{ "type": "paragraph", "attrs": { "id": null, "textAlign": null, "indent": 0 }, "content": [
                { "type": "text", "text": "Hello " },
                { "type": "text", "text": "bold", "marks": [{ "type": "bold" }] },
                { "type": "text", "text": " " },
                { "type": "text", "text": "link", "marks": [{ "type": "link", "attrs": { "href": "https://x.y", "target": "_blank", "rel": "noopener noreferrer nofollow", "class": null, "internal": false } }] },
            ] }] })
        );
    }

    #[test]
    fn empty_input_is_one_empty_paragraph() {
        assert_eq!(parse(""), json!({ "type": "doc", "content": [paragraph()] }));
    }

    #[test]
    fn deep_nesting_is_refused() {
        let quotes = ">".repeat(MAX_DEPTH + 1) + " x";
        assert_eq!(markdown_to_doc(&quotes), Err(ParseError::TooDeep));
        let marks = "[".repeat(MAX_DEPTH) + "x" + &"](a)".repeat(MAX_DEPTH);
        assert_eq!(markdown_to_doc(&marks), Err(ParseError::TooDeep));
        assert!(markdown_to_doc(&(">".repeat(20) + " x")).is_ok());
    }

    #[test]
    fn quadratic_input_is_refused() {
        // Every `**` scans the rest of the text for its closing delimiter.
        let open = "**a ".repeat(20_000);
        assert_eq!(markdown_to_doc(&open), Err(ParseError::TooComplex));
        let tags = "<b>".repeat(20_000);
        assert_eq!(markdown_to_doc(&tags), Err(ParseError::TooComplex));
    }

    #[test]
    fn a_document_too_large_to_build_is_refused() {
        // A row of a few characters stands for hundreds of empty cells.
        let table = "a".to_string() + &"|".repeat(700) + "\n-\n" + &"|\n".repeat(400);
        assert_eq!(table.len(), 1_504);
        assert_eq!(markdown_to_doc(&table), Err(ParseError::TooLarge));
        // Refused before its cells are built, not once they are.
        assert!(BUILT.with(Cell::get) < 10, "built {}", BUILT.with(Cell::get));
        // Nesting holds a copy of the body at every level.
        let nested = |levels: usize| "<details>\n".repeat(levels) + &"word ".repeat(90_000) + "\n" + &"</details>\n".repeat(levels);
        assert_eq!(markdown_to_doc(&nested(60)), Err(ParseError::TooLarge));
        assert_eq!(markdown_to_doc(&nested(5)).map(drop), Ok(()));
        // Short lines, each a paragraph, or each a run of formatting.
        assert_eq!(markdown_to_doc(&"a\n\n".repeat(30_000)), Err(ParseError::TooLarge));
        assert_eq!(markdown_to_doc(&"**a** ".repeat(30_000)), Err(ParseError::TooLarge));
        // A long page is far inside the limit.
        let page = "## Notes\n\nSome **bold** and *italic* text with a [link](https://example.com).\n\n- one\n- two\n\n".repeat(120);
        assert!(markdown_to_doc(&page).is_ok());
        let table = "| a | b | c |\n| - | - | - |\n".to_string() + &"| x | y | z |\n".repeat(200);
        assert!(markdown_to_doc(&table).is_ok());
    }

    #[test]
    fn footnote_references_are_numbered_without_searching() {
        // More labels than a document may hold, so only the lookup is timed:
        // searching the labels for each would take minutes.
        let mut notes = Notes::default();
        let started = std::time::Instant::now();
        for i in 0..200_000 {
            assert_eq!(notes.number(&i.to_string()), i + 1);
        }
        assert_eq!(notes.number("7"), 8);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
        // A label referenced, then defined, then referenced keeps its first number.
        let doc = markdown_to_doc("[^b] [^a]\n\n[^a]: Note.\n\n[^a]").unwrap();
        let numbers: Vec<&Value> = doc["content"].as_array().unwrap()[..3].iter().flat_map(|p| p["content"].as_array().unwrap()).filter(|n| n["type"] == "footnoteReference").map(|n| &n["attrs"]["referenceNumber"]).collect();
        assert_eq!(numbers, [&json!("1"), &json!("2"), &json!("2")]);
    }

    #[test]
    fn inherited_names_are_text() {
        let doc = parse("<constructor>x</constructor>");
        assert_eq!(doc["content"][0]["content"], json!([{ "type": "text", "text": "<constructor>x</constructor>" }]));
    }
}
