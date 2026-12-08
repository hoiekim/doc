//! Full-text search over pages.

use std::collections::HashSet;
use std::sync::OnceLock;

use hoie_database_client::{coalesce, col, greatest, Expr, KeyRange, Query};
use regex::Regex;
use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use crate::db::{self, db, Cell, Row};
use crate::http::Result;
use crate::jsutil::{escape_html, js_trim, take_chars, utf16_len};
use crate::pages::{to_tree_item, tree_columns};
use crate::spaces::space_ref_json;
use crate::validate::JS_SPACE;

const MAX_WORDS: usize = 8;
const WINDOW: usize = 200;
const MAX_QUERY: usize = 200;

/// Search words: letters and digits only, lower-cased and NFKC-normalised.
pub fn search_words(query: &str) -> Vec<String> {
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    let split = SPLIT.get_or_init(|| Regex::new(r"[^\p{L}\p{N}]+").expect("word pattern"));
    let normalized = query.nfkc().collect::<String>().to_lowercase();
    let mut words: Vec<String> = Vec::new();
    for word in split.split(&normalized) {
        if word.is_empty() {
            continue;
        }
        let word = take_chars(word, 50).to_string();
        if !words.contains(&word) {
            words.push(word);
        }
    }
    words.truncate(MAX_WORDS);
    words
}

/// Escapes the characters `LIKE` gives meaning to, so a value matches literally.
pub fn escape_like(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '\\' || ch == '%' || ch == '_' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// UTF-16 units as a string; half of a surrogate pair cut by a window stays half.
fn units_to_string(units: &[u16]) -> String {
    crate::jsutil::from_utf16_units(units)
}

/// The search terms of one query, compiled once for every excerpt it marks.
pub struct Highlighter {
    pattern: Option<fancy_regex::Regex>,
}

impl Highlighter {
    pub fn new(words: &[String], raw_query: &str) -> Highlighter {
        let mut terms: Vec<String> = Vec::new();
        for term in std::iter::once(js_trim(raw_query).to_lowercase()).chain(words.iter().cloned()) {
            if !term.is_empty() && !terms.contains(&term) {
                terms.push(term);
            }
        }
        terms.sort_by_key(|term| std::cmp::Reverse(utf16_len(term)));
        if terms.is_empty() {
            return Highlighter { pattern: None };
        }
        let alternatives = terms.iter().map(|term| regex::escape(term)).collect::<Vec<_>>().join("|");
        // A match at the start of a word is extended to the whole word, mirroring prefix search.
        let pattern = format!(r"(?i)(?<![\p{{L}}\p{{N}}])(?:{alternatives})[\p{{L}}\p{{N}}]*|(?:{alternatives})");
        Highlighter { pattern: fancy_regex::Regex::new(&pattern).ok() }
    }

    /// A ~200 character excerpt of `text` around the first match, HTML-escaped,
    /// with every occurrence of a search word wrapped in `<mark>`.
    pub fn highlight(&self, text: Option<&str>) -> String {
        static SPACES: OnceLock<Regex> = OnceLock::new();
        let spaces = SPACES.get_or_init(|| Regex::new(&format!("[{JS_SPACE}]+")).expect("space pattern"));
        let collapsed = spaces.replace_all(text.unwrap_or(""), " ");
        let source = js_trim(&collapsed);
        if source.is_empty() {
            return String::new();
        }
        let units: Vec<u16> = crate::jsutil::utf16_units(source);
        let Some(pattern) = &self.pattern else {
            return escape_html(&units_to_string(&units[..units.len().min(WINDOW)]));
        };
        let first = pattern.find(source).ok().flatten().map(|m| utf16_len(&source[..m.start()]));
        let mut start = 0usize;
        if let Some(index) = first {
            if index * 3 > WINDOW {
                start = index - WINDOW / 3;
                if let Some(space) = units[start..].iter().position(|unit| *unit == 0x20).map(|at| at + start) {
                    if space < index {
                        start = space + 1;
                    }
                }
            }
        }
        let mut end = units.len().min(start + WINDOW);
        if end < units.len() {
            if let Some(space) = units[..=end].iter().rposition(|unit| *unit == 0x20) {
                if space > start + WINDOW / 2 {
                    end = space;
                }
            }
        }
        let excerpt = units_to_string(&units[start..end]);
        let mut html = String::new();
        let mut last = 0usize;
        for found in pattern.find_iter(&excerpt) {
            let Ok(found) = found else { break };
            html.push_str(&escape_html(&excerpt[last..found.start()]));
            html.push_str("<mark>");
            html.push_str(&escape_html(found.as_str()));
            html.push_str("</mark>");
            last = found.end();
        }
        html.push_str(&escape_html(&excerpt[last..]));
        format!("{}{}{}", if start > 0 { "…" } else { "" }, html, if end < units.len() { "…" } else { "" })
    }
}

/// The text with the query's matches highlighted.
pub fn highlight(text: Option<&str>, words: &[String], raw_query: &str) -> String {
    Highlighter::new(words, raw_query).highlight(text)
}

pub struct SearchOptions {
    pub query: String,
    /// Condition restricting which pages (aliased `p`) may match.
    pub scope: Expr,
    pub title_only: bool,
    pub limit: i64,
    pub offset: i64,
}

fn row_rank(row: &Row) -> f64 {
    match row.cell("rank") {
        Cell::Float(f) => *f,
        Cell::Int(i) => *i as f64,
        _ => 0.0,
    }
}

/// Full-text prefix search over titles and text, with a substring fallback so
/// text without word boundaries (e.g. CJK) still matches. Each result is a tree
/// item with `space`, `highlight` and `updatedAt`.
pub async fn search_pages(options: SearchOptions) -> Result<Vec<Map<String, Value>>> {
    let raw = take_chars(js_trim(&options.query), MAX_QUERY).to_string();
    let words = search_words(&raw);
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let lower = raw.to_lowercase();
    let like = format!("%{}%", escape_like(&lower));
    let first = words.first().cloned().unwrap_or_else(|| lower.clone());
    let snippet_expr = |needle: &str| {
        if options.title_only {
            col("p.title")
        } else {
            col("p.text_content").substr(greatest([Expr::from(1i64), col("p.text_content").lower().strpos(db::text(needle)) - 100]), 400)
        }
    };
    let exact_title = || coalesce([col("p.title"), Expr::from("")]).lower().eq(db::text(&lower));
    let offset = options.offset.max(0) as usize;
    let limit = options.limit.max(0) as usize;
    let fetch_limit = (offset + limit) as u64;

    let fts_rows = if !words.is_empty() {
        let index = if options.title_only { "pages_title_search" } else { "pages_search" };
        let fts_query = words.join(" ");
        db().query(
            tree_columns(
                Query::table("pages")
                    .alias("p")
                    .search(index, std::iter::empty::<Expr>(), db::text(&fts_query))
                    .match_prefix()
                    .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                    .filter(col("p.deleted_at").is_null())
                    .filter(options.scope.clone()),
            )
            .select("updated_at", col("p.updated_at"))
            .select("space", space_ref_json("s"))
            .select("snippet", snippet_expr(&first))
            .select("exact_title", exact_title())
            .select("rank", Expr::Rank)
            .order_by(exact_title().desc())
            .order_by(Expr::Rank.desc())
            .order_by(col("p.updated_at").desc())
            .order_by(col("p.id"))
            .limit(fetch_limit),
        )
        .await?
    } else {
        Vec::new()
    };

    let title_rows = db()
        .query(
            tree_columns(
                Query::table("pages")
                    .alias("p")
                    .index("pages_updated_idx", KeyRange::all())
                    .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                    .filter(options.scope.clone())
                    .filter(coalesce([col("p.title"), Expr::from("")]).lower().like(db::text(&like))),
            )
            .select("updated_at", col("p.updated_at"))
            .select("space", space_ref_json("s"))
            .select("snippet", snippet_expr(&first))
            .select("exact_title", exact_title())
            .order_by(exact_title().desc())
            .order_by(col("p.updated_at").desc())
            .order_by(col("p.id"))
            .limit(fetch_limit),
        )
        .await?;

    struct Hit {
        row: Row,
        exact: bool,
        rank: f64,
        updated_at: i64,
        id: String,
    }
    let mut hits: Vec<Hit> = Vec::with_capacity(fts_rows.len() + title_rows.len());
    let mut seen: HashSet<String> = HashSet::new();
    for row in fts_rows {
        let id = row.str("id");
        if seen.insert(id.clone()) {
            let exact = row.bool("exact_title");
            let rank = row_rank(&row);
            let updated_at = row.opt_micros("updated_at").unwrap_or_default();
            hits.push(Hit { row, exact, rank, updated_at, id });
        }
    }
    for row in title_rows {
        let id = row.str("id");
        if seen.insert(id.clone()) {
            let exact = row.bool("exact_title");
            let updated_at = row.opt_micros("updated_at").unwrap_or_default();
            hits.push(Hit { row, exact, rank: 0.0, updated_at, id });
        }
    }
    hits.sort_by(|a, b| {
        b.exact
            .cmp(&a.exact)
            .then_with(|| b.rank.total_cmp(&a.rank))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut rows: Vec<Row> = hits.into_iter().skip(offset).take(limit).map(|h| h.row).collect();

    if rows.is_empty() && !options.title_only && options.offset == 0 {
        rows = db()
            .query(
                tree_columns(
                    Query::table("pages")
                        .alias("p")
                        .index("pages_updated_idx", KeyRange::all())
                        .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                        .filter(options.scope)
                        .filter(col("p.text_content").lower().like(db::text(&like))),
                )
                .select("updated_at", col("p.updated_at"))
                .select("space", space_ref_json("s"))
                .select("snippet", snippet_expr(&lower))
                .limit(options.limit.min(20) as u64),
            )
            .await?;
    }
    let marker = Highlighter::new(&words, &raw);
    Ok(rows
        .iter()
        .map(|row| {
            let from_text = marker.highlight(row.opt_str("snippet").as_deref());
            let title = row.opt_str("title").filter(|title| !title.is_empty());
            let shown = match title {
                Some(title) if !from_text.contains("<mark>") => {
                    let from_title = marker.highlight(Some(&title));
                    if from_title.is_empty() {
                        from_text
                    } else {
                        from_title
                    }
                }
                _ => from_text,
            };
            let mut item = to_tree_item(row);
            item.insert("space".into(), row.json("space"));
            item.insert("highlight".into(), Value::String(shown));
            item.insert("updatedAt".into(), Value::String(row.iso("updated_at")));
            item
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn splits_words() {
        assert_eq!(search_words("Hello, WORLD! hello"), words(&["hello", "world"]));
        assert_eq!(search_words("ｆｕｌｌ width"), words(&["full", "width"]));
        assert_eq!(search_words("a b c d e f g h i j").len(), 8);
        assert_eq!(search_words("  ..  "), Vec::<String>::new());
    }

    #[test]
    fn marks_matches() {
        assert_eq!(highlight(Some("Hello world"), &words(&["wor"]), "wor"), "Hello <mark>world</mark>");
        assert_eq!(highlight(Some("a <b> hello"), &words(&["hello"]), "hello"), "a &lt;b&gt; <mark>hello</mark>");
        assert_eq!(highlight(Some("  spaced \n out  "), &[], ""), "spaced out");
        assert_eq!(highlight(None, &words(&["x"]), "x"), "");
        assert_eq!(highlight(Some("unworldly"), &words(&["world"]), "world"), "un<mark>world</mark>ly");
    }
}
