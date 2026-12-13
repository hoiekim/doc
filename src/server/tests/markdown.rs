//! Holds the Markdown parser port (`src/common/editor/markdown_parse.rs`) to
//! `markdownToDoc` of `client/common/editor/markdown.ts`, through
//! `fixtures/markdown.json` (written by `fixtures/gen-markdown.ts`) and the
//! Markdown section of `fixtures/export.json`.
//!
//! Every comparison is of the whole document as `JSON.stringify` writes it,
//! so key order counts. Random cases hold a digest of that text.
//!
//! Where the port knowingly answers differently: a tag named after a property
//! every JavaScript object inherits (`<constructor>`, `<__proto__>`) is text,
//! because the original puts a function or an empty object among the marks, a
//! document the editor cannot hold (`inherited_names_are_text` in the
//! module). Input past a limit (`MAX_DEPTH`, `MAX_WORK`, `MAX_OUTPUT`,
//! `MAX_COPIED`) is an error, where the original keeps going.

mod support;

use doc_server::common::editor::markdown_parse::markdown_to_doc;
use doc_server::jsutil::{from_utf16_units, js_json};
use serde_json::Value;
use sha2::{Digest, Sha256};
use support::fixture;

/// `digest` in fixtures/lib.ts.
fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn source(case: &Value) -> String {
    match case.get("units") {
        Some(units) => {
            let units: Vec<u16> = units.as_array().expect("units").iter().map(|u| u.as_u64().expect("a unit") as u16).collect();
            from_utf16_units(&units)
        }
        None => case["source"].as_str().expect("source").to_owned(),
    }
}

fn check(name: &str, case: &Value) {
    let source = source(case);
    let doc = markdown_to_doc(&source).unwrap_or_else(|e| panic!("{name}: {e}"));
    let json = js_json(&doc);
    match case.get("doc") {
        Some(expected) => assert_eq!(json, js_json(expected), "{name}: {source:?}"),
        None => assert_eq!(digest(&json), case["digest"].as_str().expect("digest"), "{name}: {source:?}\n{json}"),
    }
}

#[test]
fn hand_written_cases_match() {
    let fixture = fixture("markdown.json");
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() > 50);
    for case in cases {
        check(case["name"].as_str().expect("name"), case);
    }
}

#[test]
fn random_cases_match() {
    let fixture = fixture("markdown.json");
    let cases = fixture["fuzz"].as_array().expect("fuzz");
    assert!(cases.len() >= 4000);
    for (i, case) in cases.iter().enumerate() {
        check(&format!("fuzz {i}"), case);
    }
}

/// The sources of `client/common/editor/markdown.test.ts` that the export
/// fixture parses.
#[test]
fn export_fixture_sources_match() {
    let fixture = fixture("export.json");
    let cases = fixture["markdown"].as_array().expect("markdown");
    assert!(!cases.is_empty());
    for case in cases {
        check(case["name"].as_str().expect("name"), case);
    }
}
