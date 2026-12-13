//! The connector's tools. Each one answers through the app's own route for
//! the same thing, as the person it acts for, so it reads and changes exactly
//! what they could in the app and nothing more: spaces they are a member of,
//! and the pages and comments in them, under their role there.
//!
//! The reading tools are every grant's. The writing tools are a grant's that
//! the person allowed to edit ([`Access::Write`]): they create pages, change
//! a page's title and text, and add and resolve comments. None of them
//! deletes or moves anything. What they write comes as Markdown and is
//! converted as a paste into the editor converts it (`markdown_parse`).

use std::sync::OnceLock;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::header::{HeaderValue, CONTENT_TYPE};
use hyper::HeaderMap;
use serde_json::{json, Map, Value};

use super::grants::Access;
use crate::app::all_routes;
use crate::auth::AuthUser;
use crate::common::editor::doc_schema::schema;
use crate::common::editor::markdown_parse::markdown_to_doc;
use crate::http::{AppError, Body, Ctx, Reply, Result, Router};
use crate::routes::pages::TITLE_RULE;
use tokio::sync::{Semaphore, SemaphorePermit};
use crate::validate::input;

/// The longest page text `read_page` returns, in characters.
const MAX_PAGE_CHARS: usize = 100_000;
/// How much of a route's answer a tool reads, in bytes: enough for one more
/// character than [`MAX_PAGE_CHARS`] at four bytes each, so a longer page is
/// still seen to be longer and is cut by characters.
const MAX_ROUTE_BYTES: usize = (MAX_PAGE_CHARS + 1) * 4;
/// The longest Markdown a writing tool takes, in characters. The page
/// content route and its live session cost memory for every character
/// written (a few hundred bytes for each), so this, with
/// the parser's node limit, keeps one write around 25 MB
/// (`src/api-tests/mcp-write-memory.test.ts`); longer text is written in
/// parts.
const MAX_MARKDOWN_CHARS: usize = 50_000;

/// The result while another write runs and more wait.
const BUSY: &str = "Other changes are being written. Try again in a moment.";

fn router() -> &'static Router {
    static ROUTER: OnceLock<Router> = OnceLock::new();
    ROUTER.get_or_init(|| Router::new(all_routes()))
}

fn uuid_property(description: &str) -> Value {
    json!({ "type": "string", "format": "uuid", "description": description })
}

fn page_property() -> Value {
    json!({ "type": "string", "description": "The page's id, or the short id in its link." })
}

fn markdown_property(description: &str) -> Value {
    json!({ "type": "string", "maxLength": MAX_MARKDOWN_CHARS, "description": description })
}

/// What a tool does to the workspace, as its annotations tell the client.
#[derive(Clone, Copy)]
enum Effect {
    Reads,
    /// Adds or changes something; `destructive` when it can replace what is there.
    Writes { destructive: bool, idempotent: bool },
}

fn tool(name: &str, title: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    tool_with(name, title, description, properties, required, Effect::Reads)
}

fn tool_with(name: &str, title: &str, description: &str, properties: Value, required: &[&str], effect: Effect) -> Value {
    let annotations = match effect {
        Effect::Reads => json!({ "title": title, "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false }),
        Effect::Writes { destructive, idempotent } => {
            json!({ "title": title, "readOnlyHint": false, "destructiveHint": destructive, "idempotentHint": idempotent, "openWorldHint": false })
        }
    };
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
        "annotations": annotations,
    })
}

/// The tools that write, which a grant that only reads neither lists nor calls.
const WRITE_TOOLS: [&str; 5] = ["create_page", "update_page", "append_to_page", "add_comment", "resolve_comment"];

/// Whether `name` is a tool that writes.
pub fn is_write_tool(name: &str) -> bool {
    WRITE_TOOLS.contains(&name)
}

/// What `tools/list` answers for a grant with `access`.
pub fn definitions(access: Access) -> Vec<Value> {
    let mut tools = read_definitions();
    if access == Access::Write {
        tools.extend(write_definitions());
    }
    tools
}

fn write_definitions() -> Vec<Value> {
    vec![
        tool_with(
            "create_page",
            "Create page",
            "Creates a page in a space, at the end of its top level or of a page's children, with a title and Markdown text.",
            json!({
                "spaceId": uuid_property("The space."),
                "parentId": uuid_property("Create it among this page's children instead of at the top level."),
                "title": { "type": "string", "maxLength": 500, "description": "The page's title." },
                "markdown": markdown_property("The page's text, as Markdown."),
            }),
            &["spaceId"],
            Effect::Writes { destructive: false, idempotent: false },
        ),
        tool_with(
            "update_page",
            "Update page",
            "Changes a page's title, or replaces its whole text with Markdown. Read the page first: the text given replaces all of it, \
             and anything Markdown cannot hold (comment highlights, synced blocks, embeds) is lost. To add to a page, use append_to_page.",
            json!({
                "pageId": page_property(),
                "title": { "type": "string", "maxLength": 500, "description": "The new title." },
                "markdown": markdown_property("The page's new text, as Markdown, in place of all of it."),
            }),
            &["pageId"],
            Effect::Writes { destructive: true, idempotent: true },
        ),
        tool_with(
            "append_to_page",
            "Append to page",
            "Adds Markdown text at the end of a page, after what it holds; on an empty page, in place of its one empty line.",
            json!({ "pageId": page_property(), "markdown": markdown_property("The text to add, as Markdown.") }),
            &["pageId", "markdown"],
            Effect::Writes { destructive: false, idempotent: false },
        ),
        tool_with(
            "add_comment",
            "Add comment",
            "Comments on a page, or replies to one of its comments. The people watching the page are notified.",
            json!({
                "pageId": page_property(),
                "markdown": markdown_property("The comment, as Markdown."),
                "replyTo": uuid_property("Reply to this comment, from list_comments, instead of starting a thread."),
            }),
            &["pageId", "markdown"],
            Effect::Writes { destructive: false, idempotent: false },
        ),
        tool_with(
            "resolve_comment",
            "Resolve comment",
            "Marks a comment thread resolved, or open again. Only a thread's first comment can be resolved.",
            json!({
                "commentId": uuid_property("The thread's first comment, from list_comments."),
                "resolved": { "type": "boolean", "description": "False opens the thread again (default true)." },
            }),
            &["commentId"],
            Effect::Writes { destructive: false, idempotent: true },
        ),
    ]
}

fn read_definitions() -> Vec<Value> {
    vec![
        tool(
            "search_pages",
            "Search pages",
            "Searches the pages the user can read by words in their title and text, best match first.",
            json!({
                "query": { "type": "string", "maxLength": 500, "description": "The words to look for." },
                "spaceId": uuid_property("Only pages of this space."),
                "titleOnly": { "type": "boolean", "description": "Match titles only." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "At most this many results (default 20)." },
                "offset": { "type": "integer", "minimum": 0, "maximum": 10000, "description": "Results to skip, to page through them." },
            }),
            &["query"],
        ),
        tool("list_spaces", "List spaces", "Lists the spaces the user is a member of.", json!({}), &[]),
        tool(
            "list_pages",
            "List pages",
            "Lists the pages at one level of a space's page tree: its top-level pages, or the children of one page.",
            json!({
                "spaceId": uuid_property("The space."),
                "parentId": uuid_property("List this page's children instead of the top-level pages."),
            }),
            &["spaceId"],
        ),
        tool(
            "recent_pages",
            "Recent pages",
            "Lists the pages the user can read, most recently changed first.",
            json!({
                "spaceId": uuid_property("Only pages of this space."),
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "description": "At most this many pages (default 20)." },
                "offset": { "type": "integer", "minimum": 0, "maximum": 100000, "description": "Pages to skip, to page through them." },
            }),
            &[],
        ),
        tool(
            "read_page",
            "Read page",
            "Reads a page: its title, place in its space and who changed it, and its text as Markdown. A database page's rows come as a table.",
            json!({ "pageId": page_property() }),
            &["pageId"],
        ),
        tool(
            "list_comments",
            "List comments",
            "Lists the comments on a page, with their replies and whether each thread is resolved.",
            json!({ "pageId": page_property() }),
            &["pageId"],
        ),
    ]
}

/// A tool's result: its data as text, and as structured content.
fn result(structured: Value, text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "structuredContent": structured, "isError": false })
}

fn data_result(data: Value) -> Value {
    // Structured content is an object: a list comes wrapped.
    let structured = if data.is_object() { data } else { json!({ "items": data }) };
    let text = serde_json::to_string_pretty(&structured).unwrap_or_default();
    result(structured, text)
}

/// A result the agent can act on: bad arguments, or what the app refused.
fn error_result(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

/// The tool's arguments, checked: strings, whole numbers and booleans become
/// query parameters by name.
struct Args<'a> {
    map: &'a Map<String, Value>,
}

impl Args<'_> {
    fn string(&self, name: &str) -> std::result::Result<Option<String>, String> {
        match self.map.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(format!("{name} must be a string.")),
        }
    }

    fn required(&self, name: &str) -> std::result::Result<String, String> {
        self.string(name)?.filter(|value| !value.is_empty()).ok_or_else(|| format!("{name} is required."))
    }

    fn integer(&self, name: &str) -> std::result::Result<Option<String>, String> {
        match self.map.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Number(number)) if number.is_i64() || number.is_u64() => Ok(Some(number.to_string())),
            Some(_) => Err(format!("{name} must be a whole number.")),
        }
    }

    fn boolean(&self, name: &str) -> std::result::Result<Option<String>, String> {
        match self.map.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(value.to_string())),
            Some(_) => Err(format!("{name} must be true or false.")),
        }
    }
}

/// A path segment from an argument: ids hold no slash, so a value with one
/// (or any other character a path would read) names nothing.
fn segment(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// What a route answered for a tool.
#[derive(Debug, PartialEq)]
enum Answer {
    Data(Value),
    Text(String),
    /// What the app refused, as it would tell the person.
    Refused(String),
}

/// Answers `GET /api{path}` with `query`, as `user`.
async fn get(user: &AuthUser, path: &str, query: Vec<(String, String)>) -> Result<Answer> {
    route(user, "GET", path, query, None).await
}

/// Answers `POST /api{path}` with a JSON body, as `user`.
async fn post(user: &AuthUser, path: &str, body: Value) -> Result<Answer> {
    route(user, "POST", path, Vec::new(), Some(body)).await
}

async fn route(user: &AuthUser, method: &str, path: &str, query: Vec<(String, String)>, body: Option<Value>) -> Result<Answer> {
    let Some(found) = router().find(method, path) else {
        return Ok(Answer::Refused("Not found.".into()));
    };
    let mut headers = HeaderMap::new();
    if body.is_some() {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    let mut ctx = Ctx {
        method: method.into(),
        path: format!("/api{path}"),
        query,
        headers,
        params: found.params,
        ip: String::new(),
        user: Some(user.clone()),
        session: None,
        cookies: Vec::new(),
        body: None,
        given_body: body.map(|body| Bytes::from(body.to_string())),
    };
    let reply = match (found.route.handler)(&mut ctx).await {
        Ok(reply) => reply,
        Err(AppError::Http(error)) => return Ok(Answer::Refused(error.message)),
        Err(error) => return Err(error),
    };
    match reply {
        Reply::Data(data) => Ok(Answer::Data(data)),
        Reply::Response(response) => {
            let status = response.status().as_u16();
            let bytes = read_capped(response.into_body(), MAX_ROUTE_BYTES).await?;
            Ok(response_answer(status, &bytes))
        }
    }
}

/// A route's answer, read no further than `cap` bytes: the tool's own copy
/// of a long answer stays small, and `read_page` cuts it by characters.
async fn read_capped(mut body: Body, cap: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Some(data) = frame.map_err(AppError::other)?.data_ref() {
            bytes.extend_from_slice(data);
        }
        if bytes.len() >= cap {
            bytes.truncate(cap);
            break;
        }
    }
    Ok(bytes)
}

/// What a route's answer tells the tool: its text, or, for an error status,
/// a refusal that gives away nothing of what the route wrote.
fn response_answer(status: u16, bytes: &[u8]) -> Answer {
    if status >= 400 {
        return Answer::Refused("The request was refused.".into());
    }
    Answer::Text(String::from_utf8_lossy(bytes).into_owned())
}

fn pairs(list: Vec<(&str, Option<String>)>) -> Vec<(String, String)> {
    list.into_iter().filter_map(|(key, value)| value.map(|value| (key.to_string(), value))).collect()
}

/// The page fields `read_page` keeps: what it is and where, not its editor state.
fn page_summary(shown: &Value) -> Value {
    let page = shown.get("page").cloned().unwrap_or(Value::Null);
    let mut summary = Map::new();
    for key in ["id", "slugId", "title", "icon", "parentId", "isBase", "createdAt", "updatedAt", "creator", "lastEditor"] {
        if let Some(value) = page.get(key) {
            summary.insert(key.into(), value.clone());
        }
    }
    if let Some(space) = shown.get("space") {
        summary.insert("space".into(), json!({ "id": space.get("id"), "name": space.get("name") }));
    }
    if let Some(breadcrumbs) = shown.get("breadcrumbs") {
        summary.insert("breadcrumbs".into(), breadcrumbs.clone());
    }
    Value::Object(summary)
}

/// The first `max` characters of `text`, and whether it was cut.
fn cut(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text.to_string(), false),
    }
}

async fn read_page(user: &AuthUser, page_id: &str) -> Result<Value> {
    let shown = match get(user, &format!("/pages/{}", segment(page_id)), Vec::new()).await? {
        Answer::Data(data) => data,
        Answer::Refused(message) => return Ok(error_result(&message)),
        Answer::Text(_) => return Err(AppError::other("the page route answered with text")),
    };
    // The export takes the page's own id; the short id in a link resolves to it above.
    let id = shown.pointer("/page/id").and_then(Value::as_str).unwrap_or(page_id).to_string();
    let query = vec![("format".to_string(), "markdown".to_string())];
    let markdown = match get(user, &format!("/pages/{}/export", segment(&id)), query).await? {
        Answer::Text(text) => text,
        Answer::Refused(message) => return Ok(error_result(&message)),
        Answer::Data(_) => return Err(AppError::other("the export route answered with data")),
    };
    let (markdown, truncated) = cut(&markdown, MAX_PAGE_CHARS);
    let mut text = markdown.clone();
    if truncated {
        text.push_str(&format!("\n\n[The page is longer than {MAX_PAGE_CHARS} characters; the rest is left out.]"));
    }
    Ok(result(json!({ "page": page_summary(&shown), "markdown": markdown, "truncated": truncated }), text))
}

async fn data_tool(user: &AuthUser, path: &str, query: Vec<(String, String)>) -> Result<Value> {
    Ok(match get(user, path, query).await? {
        Answer::Data(data) => data_result(data),
        Answer::Text(text) => result(json!({ "text": text }), text),
        Answer::Refused(message) => error_result(&message),
    })
}

/// Drops empty text nodes, which a document may not hold, and joins
/// neighbouring text with the same marks, as the editor would on loading it.
fn tidy(node: &mut Value) {
    let Some(content) = node.get_mut("content").and_then(Value::as_array_mut) else { return };
    let mut kept: Vec<Value> = Vec::with_capacity(content.len());
    for mut child in content.drain(..) {
        if child.get("type").and_then(Value::as_str) == Some("text") {
            if child.get("text").and_then(Value::as_str).is_none_or(str::is_empty) {
                continue;
            }
            if let Some(last) = kept.last_mut() {
                let marks = |node: &Value| node.get("marks").cloned().filter(|marks| marks.as_array().is_some_and(|list| !list.is_empty()));
                if last.get("type").and_then(Value::as_str) == Some("text") && marks(last) == marks(&child) {
                    let joined = format!("{}{}", last["text"].as_str().unwrap_or_default(), child["text"].as_str().unwrap_or_default());
                    last["text"] = Value::String(joined);
                    continue;
                }
            }
        } else {
            tidy(&mut child);
        }
        kept.push(child);
    }
    *content = kept;
}

/// A write tool's turn: a place among the few that may wait, then the one
/// turn to write, both held until the tool has its answer.
struct Turn<'a> {
    _place: SemaphorePermit<'a>,
    _turn: SemaphorePermit<'a>,
}

/// A turn of `writing`, waiting with a place of `waiting`; `None` when every
/// place is taken. A write holds its converted document and the route's
/// copies of it, tens of megabytes at the limits, and the server's memory is
/// small: writes take turns, and a call past the few waiting is refused
/// rather than held with its input.
async fn take_turn<'a>(waiting: &'a Semaphore, writing: &'a Semaphore) -> Result<Option<Turn<'a>>> {
    let Ok(place) = waiting.try_acquire() else {
        return Ok(None);
    };
    let turn = writing.acquire().await.map_err(AppError::other)?;
    Ok(Some(Turn { _place: place, _turn: turn }))
}

type WriterJob = Box<dyn FnOnce() + Send>;

/// Runs `make`'s future to its end on the one thread that writes, and gives
/// its output. A write allocates tens of megabytes in many small pieces, and
/// the allocator keeps what a thread frees for that thread's next use: were
/// writes to run on whichever thread is free, each thread would keep its own
/// tens of megabytes. On one thread, each write reuses what the last one
/// freed. The future runs with the server's runtime, so what it spawns,
/// waits on or reads runs as anywhere else; its conversion, which takes up
/// to a second without waiting on anything, holds only this thread.
async fn on_writer<T: Send + 'static>(future: impl std::future::Future<Output = T> + Send + 'static) -> Result<T> {
    static WRITER: OnceLock<std::sync::mpsc::Sender<WriterJob>> = OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        let (jobs, received) = std::sync::mpsc::channel::<WriterJob>();
        std::thread::Builder::new()
            .name("mcp-writer".into())
            .spawn(move || {
                for job in received {
                    // A job that panics drops its answer's sender: its caller
                    // gets an error, and the thread goes on to the next.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .expect("the writing thread starts");
        jobs
    });
    let runtime = tokio::runtime::Handle::current();
    let (answer, answered) = tokio::sync::oneshot::channel();
    writer
        .send(Box::new(move || {
            let _ = answer.send(runtime.block_on(future));
        }))
        .map_err(AppError::other)?;
    answered.await.map_err(AppError::other)
}

/// The document Markdown converts to, or why it can't be one. Writes run on
/// their own thread (`on_writer`), so the conversion runs in place.
async fn markdown_doc(markdown: String) -> Result<std::result::Result<Value, String>> {
    if markdown.chars().count() > MAX_MARKDOWN_CHARS {
        return Ok(Err(format!("markdown is longer than {MAX_MARKDOWN_CHARS} characters.")));
    }
    let converted = markdown_to_doc(&markdown).map(|mut doc| {
        tidy(&mut doc);
        doc
    });
    Ok(match converted {
        Ok(doc) if schema().check(&doc).is_none() => Ok(doc),
        Ok(_) => Err("The Markdown could not be converted into a page.".into()),
        Err(error) => Err(format!("{error}.")),
    })
}

/// A route's answer to a writing tool: its data, or the result to give.
fn written(answer: Answer) -> std::result::Result<Value, Value> {
    match answer {
        Answer::Data(data) => Ok(data),
        Answer::Refused(message) => Err(error_result(&message)),
        Answer::Text(text) => Err(error_result(&text)),
    }
}

/// The page a writing tool left, as `read_page` describes one.
fn page_result(data: &Value) -> Value {
    data_result(json!({ "page": page_summary(data) }))
}

/// Runs a writing tool; `Ok(Err(result))` is a refusal or a bad argument.
async fn write(user: &AuthUser, name: &str, args: &Args<'_>) -> Result<std::result::Result<Value, Value>> {
    macro_rules! arg {
        ($value:expr) => {
            match $value {
                Ok(value) => value,
                Err(message) => return Ok(Err(error_result(&message))),
            }
        };
    }
    macro_rules! doc {
        ($markdown:expr) => {
            match markdown_doc($markdown).await? {
                Ok(doc) => doc,
                Err(message) => return Ok(Err(error_result(&message))),
            }
        };
    }
    macro_rules! routed {
        ($answer:expr) => {
            match written($answer.await?) {
                Ok(data) => data,
                Err(refused) => return Ok(Err(refused)),
            }
        };
    }
    Ok(Ok(match name {
        "create_page" => {
            let space_id = arg!(args.required("spaceId"));
            let parent_id = arg!(args.string("parentId"));
            let title = arg!(args.string("title"));
            let markdown = arg!(args.string("markdown"));
            let mut body = json!({ "spaceId": space_id, "parentId": parent_id, "title": title });
            if let Some(markdown) = markdown {
                body["content"] = doc!(markdown);
            }
            page_result(&routed!(post(user, "/pages", body)))
        }
        "update_page" => {
            let page_id = arg!(args.required("pageId"));
            let title = arg!(args.string("title"));
            let markdown = arg!(args.string("markdown"));
            if title.is_none() && markdown.is_none() {
                return Ok(Err(error_result("Give a title, markdown or both.")));
            }
            // The title is checked by the update route's own rule before
            // anything is sent, so a title it would refuse cannot leave the
            // text replaced and the call answering that it failed.
            if let Some(title) = &title {
                if let Err(AppError::Http(error)) = input(Map::from_iter([("title".to_string(), Value::String(title.clone()))])).nullable_string("title", TITLE_RULE) {
                    return Ok(Err(error_result(&error.message)));
                }
            }
            let content = match markdown {
                Some(markdown) => Some(doc!(markdown)),
                None => None,
            };
            let path = format!("/pages/{}", segment(&page_id));
            let mut page = Value::Null;
            if let Some(content) = content {
                page = routed!(post(user, &format!("{path}/content"), json!({ "content": content })));
            }
            if let Some(title) = title {
                page = routed!(post(user, &format!("{path}/update"), json!({ "title": title })));
            }
            page_result(&page)
        }
        "append_to_page" => {
            let page_id = arg!(args.required("pageId"));
            let content = doc!(arg!(args.required("markdown")));
            page_result(&routed!(post(user, &format!("/pages/{}/content", segment(&page_id)), json!({ "content": content, "append": true }))))
        }
        "add_comment" => {
            let page = arg!(args.required("pageId"));
            let reply_to = arg!(args.string("replyTo"));
            let body = doc!(arg!(args.required("markdown")));
            // The comment route takes the page's own id; the short id in a link resolves to it.
            let shown = routed!(get(user, &format!("/pages/{}", segment(&page)), Vec::new()));
            let page_id = shown.pointer("/page/id").cloned().unwrap_or(Value::Null);
            data_result(routed!(post(user, "/comments", json!({ "pageId": page_id, "body": body, "parentId": reply_to }))))
        }
        "resolve_comment" => {
            let comment_id = arg!(args.required("commentId"));
            let resolved = arg!(args.boolean("resolved")).is_none_or(|resolved| resolved == "true");
            data_result(routed!(post(user, &format!("/comments/{}/resolve", segment(&comment_id)), json!({ "resolved": resolved }))))
        }
        _ => return Err(AppError::other(format!("{name} is not a tool that writes"))),
    }))
}

/// What `call` made of a `tools/call`.
#[derive(Debug, PartialEq)]
pub enum Called {
    /// The tool's result, which may be an error result.
    Result(Value),
    /// No tool has the name.
    Unknown,
    /// A tool that writes, called with access that only reads.
    NotGranted,
}

/// Runs tool `name` as `user`, with the grant's `access`: a tool that writes
/// is refused here, so every caller holds a grant to what it gave. A refusal
/// or bad argument is a result with `isError`; an `Err` is a fault.
pub async fn call(user: &AuthUser, access: Access, name: &str, arguments: &Value) -> Result<Called> {
    if is_write_tool(name) && access != Access::Write {
        return Ok(Called::NotGranted);
    }
    let empty = Map::new();
    let map = match arguments {
        Value::Object(map) => map,
        Value::Null => &empty,
        _ => return Ok(Called::Result(error_result("arguments must be an object."))),
    };
    let args = Args { map };
    if is_write_tool(name) {
        // One write at a time, with three waiting (`take_turn`), on the
        // writing thread (`on_writer`).
        static WAITING: Semaphore = Semaphore::const_new(4);
        static WRITING: Semaphore = Semaphore::const_new(1);
        let Some(_turn) = take_turn(&WAITING, &WRITING).await? else {
            return Ok(Called::Result(error_result(BUSY)));
        };
        let (user, name, map) = (user.clone(), name.to_string(), map.clone());
        let outcome = on_writer(async move { write(&user, &name, &Args { map: &map }).await }).await?;
        return Ok(Called::Result(match outcome? {
            Ok(result) | Err(result) => result,
        }));
    }
    let outcome: std::result::Result<_, String> = (|| {
        Ok(match name {
            "search_pages" => Some((
                "/search".to_string(),
                pairs(vec![
                    ("q", Some(args.required("query")?)),
                    ("spaceId", args.string("spaceId")?),
                    ("titleOnly", args.boolean("titleOnly")?),
                    ("limit", args.integer("limit")?),
                    ("offset", args.integer("offset")?),
                ]),
            )),
            "list_spaces" => Some(("/spaces".to_string(), Vec::new())),
            "list_pages" => Some((format!("/spaces/{}/pages", segment(&args.required("spaceId")?)), pairs(vec![("parentId", args.string("parentId")?)]))),
            "recent_pages" => Some((
                "/pages/recent".to_string(),
                pairs(vec![("spaceId", args.string("spaceId")?), ("limit", args.integer("limit")?), ("offset", args.integer("offset")?)]),
            )),
            "list_comments" => Some((format!("/pages/{}/comments", segment(&args.required("pageId")?)), Vec::new())),
            "read_page" => Some((args.required("pageId")?, Vec::new())),
            _ => None,
        })
    })();
    let (path, query) = match outcome {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(Called::Unknown),
        Err(message) => return Ok(Called::Result(error_result(&message))),
    };
    let answer = if name == "read_page" { read_page(user, &path).await? } else { data_tool(user, &path, query).await? };
    Ok(Called::Result(answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::full_body;
    use http_body_util::StreamBody;
    use hyper::body::Frame;

    #[test]
    fn a_route_s_error_status_is_a_refusal_and_any_other_its_text() {
        assert_eq!(response_answer(200, "# Page".as_bytes()), Answer::Text("# Page".into()));
        assert_eq!(response_answer(399, b"moved"), Answer::Text("moved".into()));
        for status in [400, 404, 500] {
            assert_eq!(response_answer(status, b"secret detail"), Answer::Refused("The request was refused.".into()), "{status}");
        }
    }

    #[tokio::test]
    async fn a_long_answer_is_read_only_up_to_the_cap() {
        assert_eq!(read_capped(full_body("abcdef"), 4).await.unwrap(), b"abcd");
        assert_eq!(read_capped(full_body("abc"), 4).await.unwrap(), b"abc");
        // Frames after the cap are never read.
        let frames = futures_util::stream::iter([
            Ok::<_, std::io::Error>(Frame::data(bytes::Bytes::from_static(b"ab"))),
            Ok(Frame::data(bytes::Bytes::from_static(b"cd"))),
            Err(std::io::Error::other("read past the cap")),
        ]);
        assert_eq!(read_capped(StreamBody::new(frames).boxed_unsync(), 4).await.unwrap(), b"abcd");
    }

    fn names(tools: &[Value]) -> Vec<&str> {
        tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect()
    }

    #[test]
    fn a_grant_that_reads_lists_only_the_tools_that_read() {
        let tools = definitions(Access::Read);
        assert_eq!(names(&tools), ["search_pages", "list_spaces", "list_pages", "recent_pages", "read_page", "list_comments"]);
        for tool in &tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["annotations"]["destructiveHint"], false);
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(!is_write_tool(tool["name"].as_str().unwrap()));
        }
        let id = "123e4567-e89b-12d3-a456-426614174000";
        for path in ["/search".to_string(), "/spaces".into(), format!("/spaces/{id}/pages"), "/pages/recent".into(), format!("/pages/{id}"), format!("/pages/{id}/export"), format!("/pages/{id}/comments")] {
            let found = router().find("GET", &path).unwrap_or_else(|| panic!("{path}"));
            assert!(!found.route.is_public, "{path}");
        }
    }

    #[test]
    fn a_grant_that_edits_also_lists_the_tools_that_write() {
        let tools = definitions(Access::Write);
        assert_eq!(
            names(&tools),
            [
                "search_pages",
                "list_spaces",
                "list_pages",
                "recent_pages",
                "read_page",
                "list_comments",
                "create_page",
                "update_page",
                "append_to_page",
                "add_comment",
                "resolve_comment"
            ]
        );
        let annotations = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap()["annotations"].clone();
        for name in WRITE_TOOLS {
            assert!(is_write_tool(name));
            assert_eq!(annotations(name)["readOnlyHint"], false, "{name}");
        }
        // Only replacing a page's text can lose what was there.
        assert_eq!(annotations("update_page")["destructiveHint"], true);
        for name in ["create_page", "append_to_page", "add_comment", "resolve_comment"] {
            assert_eq!(annotations(name)["destructiveHint"], false, "{name}");
        }
        let id = "123e4567-e89b-12d3-a456-426614174000";
        for path in ["/pages".to_string(), format!("/pages/{id}/update"), format!("/pages/{id}/content"), "/comments".into(), format!("/comments/{id}/resolve")] {
            let found = router().find("POST", &path).unwrap_or_else(|| panic!("{path}"));
            assert!(!found.route.is_public, "{path}");
        }
    }

    #[test]
    fn converted_markdown_drops_empty_text_and_joins_text_with_the_same_marks() {
        let bold = json!([{ "type": "bold" }]);
        let mut doc = json!({ "type": "doc", "content": [{ "type": "paragraph", "content": [
            { "type": "text", "text": "a" },
            { "type": "text", "text": "" },
            { "type": "text", "text": "b", "marks": [] },
            { "type": "text", "text": "c", "marks": bold },
            { "type": "text", "text": "d", "marks": bold },
            { "type": "hardBreak" },
            { "type": "text", "text": "e" },
        ] }] });
        tidy(&mut doc);
        assert_eq!(
            doc,
            json!({ "type": "doc", "content": [{ "type": "paragraph", "content": [
                { "type": "text", "text": "ab" },
                { "type": "text", "text": "cd", "marks": bold },
                { "type": "hardBreak" },
                { "type": "text", "text": "e" },
            ] }] })
        );
    }

    fn user() -> AuthUser {
        AuthUser {
            id: "123e4567-e89b-12d3-a456-426614174000".into(),
            email: "alice@example.test".into(),
            name: "Alice".into(),
            avatar: None,
            role: "member".into(),
            locale: None,
            timezone: None,
            preferences: json!({}),
            created_at: None,
            last_login_at: None,
            deactivated_at: None,
            auth_sub: None,
            email_from_provider: false,
            password_hash: None,
        }
    }

    #[tokio::test]
    async fn a_tool_that_writes_runs_only_for_access_that_edits() {
        for name in WRITE_TOOLS {
            assert_eq!(call(&user(), Access::Read, name, &json!({})).await.unwrap(), Called::NotGranted, "{name}");
            // With edit access it runs, and here stops at its arguments.
            assert!(matches!(call(&user(), Access::Write, name, &json!(7)).await.unwrap(), Called::Result(_)), "{name}");
        }
        assert_eq!(call(&user(), Access::Write, "delete_page", &json!({})).await.unwrap(), Called::Unknown);
    }

    #[tokio::test]
    async fn a_title_the_route_would_refuse_is_refused_before_anything_is_sent() {
        // No database here: the refusal comes before any route is called.
        let args = json!({ "pageId": "Notes-abc", "title": "x".repeat(501), "markdown": "New text." });
        let Called::Result(result) = call(&user(), Access::Write, "update_page", &args).await.unwrap() else { panic!("not a result") };
        assert_eq!(result, error_result("title must be at most 500 characters"));
    }

    #[tokio::test]
    async fn markdown_becomes_a_valid_document_or_a_reason() {
        let doc = markdown_doc("# Plan\n\n- one\n- **two**".into()).await.unwrap().unwrap();
        assert_eq!(schema().check(&doc), None);
        assert_eq!(doc["content"][0]["type"], "heading");
        assert_eq!(doc["content"][1]["type"], "bulletList");
        // A table cell whose text ends in spaces before a break leaves empty text behind.
        let table = markdown_doc("| a |\n| - |\n| **a**  <br>b |".into()).await.unwrap().unwrap();
        assert_eq!(schema().check(&table), None);
        assert_eq!(markdown_doc(format!("{} x", ">".repeat(65))).await.unwrap(), Err("the Markdown is nested more than 64 levels deep.".into()));
        assert_eq!(markdown_doc("a\n\n".repeat(16_000)).await.unwrap(), Err("the Markdown makes a page too large to convert.".into()));
        assert_eq!(markdown_doc("**a** ".repeat(8_000)).await.unwrap(), Err("the Markdown makes a page too large to convert.".into()));
        assert_eq!(
            markdown_doc("a".repeat(MAX_MARKDOWN_CHARS + 1)).await.unwrap(),
            Err(format!("markdown is longer than {MAX_MARKDOWN_CHARS} characters."))
        );
    }

    #[tokio::test]
    async fn writes_take_turns_and_too_many_waiting_are_refused() {
        let (waiting, writing) = (Semaphore::new(2), Semaphore::new(1));
        let first = take_turn(&waiting, &writing).await.unwrap().unwrap();
        // The second waits for the first's turn; with it, every place is taken.
        let second = take_turn(&waiting, &writing);
        tokio::pin!(second);
        assert!(futures_util::poll!(second.as_mut()).is_pending());
        assert!(take_turn(&waiting, &writing).await.unwrap().is_none());
        drop(first);
        let second = second.await.unwrap().unwrap();
        // A turn is held until it is dropped: a place is free, the turn is not.
        let third = take_turn(&waiting, &writing);
        tokio::pin!(third);
        assert!(futures_util::poll!(third.as_mut()).is_pending());
        drop(second);
        assert!(third.await.unwrap().is_some());
    }

    #[test]
    fn arguments_go_into_one_path_segment() {
        assert_eq!(segment("abc-123"), "abc-123");
        assert_eq!(segment("../../spaces"), "..%2F..%2Fspaces");
        assert!(router().find("GET", &format!("/pages/{}", segment("x/comments"))).is_some_and(|found| found.route.path == "/pages/:page"));
    }

    #[test]
    fn long_pages_are_cut_on_a_character() {
        assert_eq!(cut("héllo", 2), ("hé".to_string(), true));
        assert_eq!(cut("héllo", 5), ("héllo".to_string(), false));
    }

    #[test]
    fn lists_come_wrapped() {
        assert_eq!(data_result(json!([1, 2]))["structuredContent"], json!({ "items": [1, 2] }));
        assert_eq!(data_result(json!({ "a": 1 }))["structuredContent"], json!({ "a": 1 }));
    }
}
