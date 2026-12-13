//! The connector's tools. Each one answers through the app's own `GET`
//! route for the same thing, as the person it acts for, so it reads exactly
//! what they could read in the app and nothing more: spaces they are a
//! member of, and the pages and comments in them. None of them changes
//! anything.

use std::sync::OnceLock;

use http_body_util::BodyExt;
use serde_json::{json, Map, Value};

use crate::app::all_routes;
use crate::auth::AuthUser;
use crate::http::{AppError, Body, Ctx, Reply, Result, Router};

/// The longest page text `read_page` returns, in characters.
const MAX_PAGE_CHARS: usize = 100_000;
/// How much of a route's answer a tool reads, in bytes: enough for one more
/// character than [`MAX_PAGE_CHARS`] at four bytes each, so a longer page is
/// still seen to be longer and is cut by characters.
const MAX_ROUTE_BYTES: usize = (MAX_PAGE_CHARS + 1) * 4;

fn router() -> &'static Router {
    static ROUTER: OnceLock<Router> = OnceLock::new();
    ROUTER.get_or_init(|| Router::new(all_routes()))
}

fn uuid_property(description: &str) -> Value {
    json!({ "type": "string", "format": "uuid", "description": description })
}

fn tool(name: &str, title: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required, "additionalProperties": false },
        "annotations": { "title": title, "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
    })
}

/// What `tools/list` answers.
pub fn definitions() -> Vec<Value> {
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
            json!({ "pageId": { "type": "string", "description": "The page's id, or the short id in its link." } }),
            &["pageId"],
        ),
        tool(
            "list_comments",
            "List comments",
            "Lists the comments on a page, with their replies and whether each thread is resolved.",
            json!({ "pageId": { "type": "string", "description": "The page's id, or the short id in its link." } }),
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
    let Some(found) = router().find("GET", path) else {
        return Ok(Answer::Refused("Not found.".into()));
    };
    let mut ctx = Ctx {
        method: "GET".into(),
        path: format!("/api{path}"),
        query,
        headers: Default::default(),
        params: found.params,
        ip: String::new(),
        user: Some(user.clone()),
        session: None,
        cookies: Vec::new(),
        body: None,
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

/// Runs a tool for `user`. `None` for a tool that does not exist; an `Err`
/// is a fault, and a refusal or bad argument is a result with `isError`.
pub async fn call(user: &AuthUser, name: &str, arguments: &Value) -> Result<Option<Value>> {
    let empty = Map::new();
    let map = match arguments {
        Value::Object(map) => map,
        Value::Null => &empty,
        _ => return Ok(Some(error_result("arguments must be an object."))),
    };
    let args = Args { map };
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
        Ok(None) => return Ok(None),
        Err(message) => return Ok(Some(error_result(&message))),
    };
    let answer = if name == "read_page" { read_page(user, &path).await? } else { data_tool(user, &path, query).await? };
    Ok(Some(answer))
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

    #[test]
    fn every_tool_is_read_only_and_routed() {
        let tools = definitions();
        let names: Vec<&str> = tools.iter().map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["search_pages", "list_spaces", "list_pages", "recent_pages", "read_page", "list_comments"]);
        for tool in &tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["annotations"]["destructiveHint"], false);
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
        let id = "123e4567-e89b-12d3-a456-426614174000";
        for path in ["/search".to_string(), "/spaces".into(), format!("/spaces/{id}/pages"), "/pages/recent".into(), format!("/pages/{id}"), format!("/pages/{id}/export"), format!("/pages/{id}/comments")] {
            let found = router().find("GET", &path).unwrap_or_else(|| panic!("{path}"));
            assert!(!found.route.is_public, "{path}");
        }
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
