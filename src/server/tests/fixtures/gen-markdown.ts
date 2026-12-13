// Writes markdown.json: what markdownToDoc of client/common/editor/markdown.ts
// makes of hand-written and of seeded random Markdown, for tests/markdown.rs to
// hold the Rust port (src/common/editor/markdown_parse.rs) to.
//
//   bun src/server/tests/fixtures/gen-markdown.ts
//
// A case gives its input as `source`, or as `units` (UTF-16 code units) where
// it holds a lone surrogate, which a fixture cannot hold as a string. It gives
// the whole document as `doc`, or a digest of `JSON.stringify` of it where the
// document holds a lone surrogate or the case is one of the random ones.
// Running the script again writes the same bytes.
import { markdownToDoc } from "client/common/editor/markdown";
import { digest, mulberry32, writeFixture } from "./lib";

const input = (source: string) => (source.isWellFormed() ? { source } : { units: Array.from({ length: source.length }, (_, i) => source.charCodeAt(i)) });

const output = (source: string) => {
  const json = JSON.stringify(markdownToDoc(source));
  const doc = JSON.parse(json) as unknown;
  return json.includes("\\ud") ? { digest: digest(json) } : { doc };
};

// ---------------------------------------------------------------------------
// Hand-written cases: the corners where JavaScript strings and regular
// expressions differ from the nearest Rust, and every construct of the parser.

const hand: Record<string, string> = {
  empty: "",
  blank: "  \n\t\n",
  "front matter": "---\ntitle: x\n---\n# Hi",
  "front matter not first": "\n---\na\n---\nb",
  "crlf and cr": "a\r\nb\rc\r\n\r\nd",
  tabs: "\tcode\n-\tlist",
  "atx levels": "# one\n## two ##\n###### six\n####### seven\n#no space\n#",
  "atx with line separator": "# a b",
  "paragraph with line separator": "a b c",
  "setext": "Title\n=====\n\nSub\n---\n\nnot\n- list",
  "hr kinds": "---\n* * *\n_ _ _\n- - -\n--\n***x",
  "fences": "```js\nlet a = 1;\n```\n~~~\ntilde\n~~~~\n````\n```\nnested\n````\n``` not closed\nbody",
  "fence indent": "  ```\n    four\n  two\n```",
  "fence with backtick lang": "``` a`b\ntext",
  "math blocks": "$$\nx^2\n$$\n$$ y $$\n$$",
  "callouts": ":::warning\nCareful\n:::\n:::nope\nx\n:::\n:::\n:::\n:::info\n:::note\ninner\n:::\nouter\n:::",
  "callout details": ":::details\nhidden\n:::",
  "quote": "> one\n> two\ncontinued\n> - item\n\n>\n>> nested",
  "quote with line separator": "> a b",
  "details html": "<details open>\n<summary>Sum *it*</summary>\n\nBody\n\n</details>\nafter",
  "details nested": "<DETAILS>\n<details><summary>in</summary>x</details>\n</Details>",
  "page break": '<div data-type="pageBreak"></div>',
  "footnotes": "Text[^1] and[^note] again[^1].\n\n[^1]: First\n    more\n\n    para\n[^note]: Second\n[^missing]",
  "footnote defined twice": "[^a]: one\n[^a]: two\nuse[^a]",
  "table": "| a | b |\n|:-|-:|\n| 1 | 2 \\| x |\n| 3<br>4 |\nafter",
  "table without pipes": "a | b\n--- | ---\nc | d",
  "table separator only colons": "a|b\n|:|:|",
  "bullet list": "- one\n- two\n  - nested\n- three\n\n- loose\n* other bullet",
  "ordered list": "3. three\n4) four\n4. four again\n0. zero\n\n1.",
  "ordered list start": "123456789. big\n0. zero start",
  "task list": "- [ ] todo\n- [x] done\n- [X]\n- not a task",
  "list item continuation": "- a\nlazy\n    deep\n\n  para\n\n  ```\n  code\n  ```",
  "list empty item": "-\n- a",
  "indented code": "    code\n      more\n\n    after blank\n\n\npara",
  "paragraph spaces": "   lead\n  second\ntrailing  \nend",
  "images": '![alt](img.png) ![](<a b.png>) ![t](x.png "title") ![](<) ![x](<y>) text ![bad](no close',
  "image only paragraph": "![a](a.png)\n![b](b.png)",
  "links": '[a](https://x.y) [b](<u v>) [c]( "t" ) [d](e "title") [[nested](n)](o) [e] (f) [no]',
  "link with marks": "[**bold** and `code`](u)",
  "autolinks": "<https://a.b/c> <mailto:x@y.z> <ftp://no> <http:>",
  "bare urls": "see https://a.b/c, www.x.y. (http://p.q) xhttp://no https://",
  "url punctuation": "https://a.b/c?d=e!) https://a.b/).,:;'\"]!?",
  "inline html": "<u>u</u> <INS>i</INS> <sub>2</sub><sup>3</sup> <mark>m</mark> <s>s</s><del>d</del><strike>k</strike> <b>b</b><strong>s</strong> <i>i</i><em>e</em> <kbd>K</kbd><code>c</code> <x>x</x> <b>open",
  "inline html lowercase shift": "İİ<b>bold</b> after",
  "br": "a<br>b<BR/>c<br  />d<br x>",
  "code spans": "`a` ``b ` c`` ` padded ` `  ` ``` unclosed `x\ny`",
  "emphasis": "**b** __b__ *i* _i_ ~~s~~ ==h== ***bi*** **unclosed *i* a_b_c _a_b",
  "emphasis with spaces": "** no** * no* a * b * c",
  "nested emphasis": "**bold *italic* bold** _a **b** c_",
  "doubled single delimiter": "*a**b* *a*",
  "strike single tilde": "~a~ ~~a~b~~",
  "escapes": "\\*not\\* \\[x\\] \\\\ \\a \\` end\\",
  "hard breaks": "line\\\nnext\nthird  \nfourth",
  "math inline": "$x$ $ y$ $z $ $1$2 $$ a$b$c $5",
  "math in code": "`$x$`",
  "html entity like": "&amp; <not a tag>",
  "astral": "😀 **😀** [😀](😀) `😀` 😀_a_😀",
  "lone surrogates": "\ud83d **\ude00** [\ud800](x) a\udfff",
  "combining": "é **é**",
  "unicode spaces": " **a**  　x　\n﻿# h",
  "next line char": "\u0085**a**\u0085",
  "carriage in code": "`a\rb`",
  "many paragraphs": "a\n\nb\n\n\nc",
};

// ---------------------------------------------------------------------------
// Random Markdown from pieces that mean something to the parser.

const random = mulberry32(0x4d44);
const int = (below: number) => Math.floor(random() * below);
const pick = <T>(items: readonly T[]): T => items[int(items.length)]!;

const LINE_STARTS = [
  "", "", "", "", "# ", "## ", "####### ", "> ", ">> ", "- ", "* ", "+ ", "1. ", "2) ", "- [ ] ", "- [x] ", "    ", "  ", "   ",
  "```", "```js", "~~~", "$$", ":::", ":::info", ":::details", "---", "***", "===", "| ", "|---|---|", "[^1]: ", "[^a]: ",
  "<details>", "<details open>", "</details>", "<summary>s</summary>", '<div data-type="pageBreak"></div>',
];
const PIECES = [
  "a", "b", "word", " ", " ", "  ", "*", "**", "_", "__", "~~", "~", "==", "`", "``", "$", "$$", "\\", "\\*", "[", "]", "(", ")",
  "](", "](x)", "[a](b)", "![", "![i](p.png)", "<", ">", "<b>", "</b>", "<i>", "</i>", "<code>", "</code>", "<mark>", "</mark>",
  "<br>", "<BR/>", "https://", "www.", "x.y", "mailto:", "<https://a.b>", "|", "\\|", ":", "-", ".", ",", "!", "?", '"', "'",
  "[^1]", "[^a]", "[^]", "#", "1", "2", " ", " ", "　", "﻿", "\u0085", "İ", "😀", "\ud83d", "\ude00",
  "é", "\t", "\r", "\r\n",
];

const randomMarkdown = () => {
  const lines: string[] = [];
  const count = 1 + int(8);
  for (let l = 0; l < count; l++) {
    let line = pick(LINE_STARTS);
    const pieces = int(10);
    for (let p = 0; p < pieces; p++) line += pick(PIECES);
    lines.push(line);
  }
  return lines.join(pick(["\n", "\n", "\n\n"]));
};

const fuzz = Array.from({ length: 4000 }, () => {
  const source = randomMarkdown();
  return { ...input(source), digest: digest(JSON.stringify(markdownToDoc(source))) };
});

await writeFixture("markdown.json", {
  cases: Object.entries(hand).map(([name, source]) => ({ name, ...input(source), ...output(source) })),
  fuzz,
});
