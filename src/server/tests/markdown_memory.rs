//! Holds the Markdown parser's memory (`src/common/editor/markdown_parse.rs`)
//! to a ceiling on inputs built to use the most: nesting that copies a body
//! at every level, a document at the size limit, a table of empty cells and
//! a footnote listed twice. A counting allocator measures the peak; this file
//! holds one test, so nothing else allocates while it runs.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use doc_server::common::editor::markdown_parse::{markdown_to_doc, ParseError};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            let now = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The most one conversion may hold at once, beyond its input.
const CEILING: usize = 48 * 1024 * 1024;

/// Bytes allocated at the peak of converting `input`, beyond what was held
/// before, and the outcome.
fn peak_of(input: &str) -> (usize, Result<(), ParseError>) {
    let before = CURRENT.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let outcome = markdown_to_doc(input).map(drop);
    (PEAK.load(Ordering::Relaxed) - before, outcome)
}

fn nested(open: &str, close: &str, levels: usize, middle: &str) -> String {
    format!("{}{middle}\n{}", format!("{open}\n").repeat(levels), format!("{close}\n").repeat(levels))
}

#[test]
fn conversion_stays_under_its_memory_ceiling() {
    let filler = "Some words in a line of text.\n".repeat(15_500);
    let paragraphs = "a\n\n".repeat(9_000);
    let cases = [
        ("details around a long text", nested("<details>", "</details>", 62, &filler)),
        ("details around many paragraphs", nested("<details>", "</details>", 62, &paragraphs)),
        ("callouts around many paragraphs", nested(":::note", ":::", 60, &paragraphs)),
        ("quotes around a long text", format!("{}x\n", "> ".repeat(60)).repeat(4_000)),
        ("list items around a long text", (0..60).map(|level| format!("{}- item\n", "  ".repeat(level))).collect::<String>() + &format!("{}{}", " ".repeat(120), "text\n").repeat(3_000)),
        ("paragraphs up to the limit", "a\n\n".repeat(9_900)),
        ("a row standing for empty cells", "a".to_string() + &"|".repeat(700) + "\n-\n" + &"|\n".repeat(400)),
        ("a footnote listed twice", format!("[^a]\n\n[^a]: {}", "**b** ".repeat(9_000))),
        ("a smaller footnote listed twice", format!("[^a]\n\n[^a]: {}", "**b** ".repeat(3_000))),
        ("details around paragraphs up to the limit", nested("<details>", "</details>", 8, &"a\n\n".repeat(9_800))),
    ];
    for (name, input) in cases {
        assert!(input.chars().count() <= 500_000, "{name}: {} characters", input.chars().count());
        let (peak, outcome) = peak_of(&input);
        eprintln!("{name}: {} characters, peak {:.1} MB, {outcome:?}", input.len(), peak as f64 / 1e6);
        assert!(peak < CEILING, "{name}: peak {peak} bytes, {outcome:?}");
    }
}
