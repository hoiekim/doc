//! Shares: managing them (`/pages/:id/share`, `/spaces/:id/shares`) and what the
//! public sees (`/public/shares/*`).

use hoie_database_client::{col, exists, list_of, now, Delete, Expr, Insert, KeyRange, Query};
use serde_json::{json, Map, Value};

use crate::bases::{load_properties, load_views, query_rows, RowQuery, RowRecord};
use crate::common::bases::Property;
use crate::common::ids::{is_slug_id, is_uuid, share_key};
use crate::content::public_doc;
use crate::db::{db, Row};
use crate::handler;
use crate::http::{empty, get, http_error, not_found, post, public_get, read_json, AppError, Ctx, Reply, Result, Route};
use crate::pages::{require_page, to_tree_item, PageOptions};
use crate::permissions::require_space_role;
use crate::ratelimit::rate_limit;
use crate::search::{search_pages, SearchOptions};
use crate::shares::{find_public_share, select_share, share_allows_page, share_json, sharing_enabled, to_share, ShareParts};
use crate::validate::{input, min_max, Input};

const MAX_TREE: u64 = 5000;
const PUBLIC_BASE_ROWS: i64 = 1000;

fn sharing_disabled() -> AppError {
    http_error(403, "sharing_disabled", "Sharing is disabled for this space or workspace")
}

async fn public_base(page_id: &str) -> Result<Value> {
    let (properties, views) = tokio::try_join!(load_properties(page_id, db()), load_views(page_id, db()))?;
    let view = views.first().cloned();
    let config = view.as_ref().and_then(|view| view.get("config"));
    let stored = RowQuery {
        filter: config.and_then(|config| config.get("filter")).filter(|filter| !filter.is_null()).cloned(),
        sorts: config.and_then(|config| config.get("sorts")).filter(|sorts| !sorts.is_null()).cloned(),
        cursor: None,
        limit: PUBLIC_BASE_ROWS,
        tz_offset: 0,
    };
    let (rows, next_cursor) = match query_rows(page_id, &properties, &stored).await {
        Ok(found) => found,
        Err(_) => query_rows(page_id, &properties, &RowQuery { limit: PUBLIC_BASE_ROWS, ..RowQuery::default() }).await?,
    };
    Ok(json!({
        "properties": properties.iter().map(Property::to_json).collect::<Vec<_>>(),
        "view": view,
        "rows": rows.iter().map(RowRecord::to_json).collect::<Vec<_>>(),
        "truncated": next_cursor.is_some(),
    }))
}

async fn public_page(row: &Row, key: &str) -> Result<Value> {
    let mut page = to_tree_item(row);
    page.insert("cover".into(), row.value("cover"));
    page.insert("content".into(), public_doc(row.opt_json("content").as_ref().filter(|content| !content.is_null()), key).unwrap_or(Value::Null));
    page.insert("createdAt".into(), Value::String(row.iso("created_at")));
    page.insert("updatedAt".into(), Value::String(row.iso("updated_at")));
    if row.bool("is_base") {
        page.insert("base".into(), public_base(&row.str("id")).await?);
    }
    Ok(Value::Object(page))
}

fn select_tree_columns(query: Query) -> Query {
    let has_children = exists(
        Query::table("pages")
            .alias("c")
            .index("pages_parent_idx", KeyRange::eq([col("p.id")]))
            .filter(col("c.deleted_at").is_null()),
    );
    query
        .select("id", col("p.id"))
        .select("slug_id", col("p.slug_id"))
        .select("title", col("p.title"))
        .select("icon", col("p.icon"))
        .select("parent_id", col("p.parent_id"))
        .select("space_id", col("p.space_id"))
        .select("position", col("p.position"))
        .select("is_base", col("p.is_base"))
        .select("has_children", has_children)
}

fn select_joined_share(query: Query) -> Query {
    select_tree_columns(
        query
            .select("share_id", col("sh.id"))
            .select("key", col("sh.key"))
            .select("include_children", col("sh.include_children"))
            .select("search_indexing", col("sh.search_indexing"))
            .select("share_created_at", col("sh.created_at")),
    )
}

/// Splits a share joined to its page (aliased `p`) into the share and the page's tree item.
fn split_joined(row: &Row) -> Result<(Value, Map<String, Value>)> {
    let share = share_json(&ShareParts {
        id: &row.str("share_id"),
        key: &row.str("key"),
        page_id: &row.str("id"),
        include_children: row.bool("include_children"),
        search_indexing: row.bool("search_indexing"),
        created_at: row.iso("share_created_at"),
        page_title: row.opt_str("title").as_deref(),
        page_slug_id: &row.str("slug_id"),
    })?;
    Ok((share, to_tree_item(row)))
}

async fn load_public_page(page_ref: &str) -> Result<Option<Row>> {
    let query = if is_uuid(page_ref) {
        Query::table("pages").alias("p").key([page_ref.to_lowercase()])
    } else if is_slug_id(page_ref) {
        Query::table("pages").alias("p").index("pages_slug_id_key", KeyRange::eq([page_ref]))
    } else {
        return Ok(None);
    };
    Ok(db()
        .first(
            select_tree_columns(query.filter(col("p.deleted_at").is_null()))
                .select("cover", col("p.cover"))
                .select("content", col("p.content"))
                .select("created_at", col("p.created_at"))
                .select("updated_at", col("p.updated_at")),
        )
        .await?)
}

/// Subtree pages under the shared root, flat and ordered by depth then position.
async fn shared_tree(root_id: &str) -> Result<Vec<Value>> {
    let rows = db()
        .query(select_tree_columns(
            Query::table("pages")
                .alias("p")
                .descendants([[root_id]], "parent_id", "pages_parent_idx")
                .prune(col("deleted_at").is_null())
                .filter(Expr::Depth.gt(0))
                .order_by(Expr::Depth)
                .order_by(col("p.parent_id"))
                .order_by(col("p.position"))
                .order_by(col("p.id"))
                .limit(MAX_TREE),
        ))
        .await?;
    Ok(rows.iter().map(|row| Value::Object(to_tree_item(row))).collect())
}

const PLAIN: PageOptions = PageOptions { with_content: false, allow_deleted: false };

async fn state(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "reader", PLAIN).await?.id();
    let own = db()
        .first(select_share(Query::table("shares").index("shares_page_id_key", KeyRange::eq([page_id.as_str()]))))
        .await?;
    let inherited = db()
        .first(select_joined_share(
            Query::table("pages")
                .alias("p")
                .ancestors([[page_id.as_str()]], "parent_id")
                .join(
                    Query::table("shares")
                        .alias("sh")
                        .index("shares_page_id_key", KeyRange::eq([col("p.id")]))
                        .filter(col("sh.include_children").eq(true)),
                )
                .filter(Expr::Depth.gt(0))
                .order_by(Expr::Depth)
                .limit(1),
        ))
        .await?;
    let own = own.as_ref().map(to_share).transpose()?;
    let inherited = match inherited {
        Some(row) => {
            let (share, page) = split_joined(&row)?;
            Some(json!({ "share": share, "page": page }))
        }
        None => None,
    };
    Ok(json!({ "share": own, "inheritedFrom": inherited }).into())
}

async fn create(ctx: &mut Ctx) -> Result<Reply> {
    let user_id = ctx.user().id.clone();
    let access = require_page(ctx.user(), ctx.param("id"), "writer", PLAIN).await?;
    let body = input(read_json(ctx).await?);
    let include_children = body.boolean("includeChildren")?;
    let search_indexing = body.boolean("searchIndexing")?;
    let enabled = db()
        .first(Query::table("spaces").alias("s").key([access.space_id()]).select("ok", sharing_enabled("s")))
        .await?;
    if !enabled.is_some_and(|row| row.bool("ok")) {
        return Err(sharing_disabled());
    }
    let page_id = access.id();
    let mut upsert = Insert::into("shares")
        .set("key", share_key())
        .set("page_id", page_id.as_str())
        .set("include_children", include_children.unwrap_or(false))
        .set("search_indexing", search_indexing.unwrap_or(false))
        .set("created_by", user_id.as_str())
        .on_conflict_update("shares_page_id_key")
        .update("updated_at", now());
    if let Some(include_children) = include_children {
        upsert = upsert.update("include_children", include_children);
    }
    if let Some(search_indexing) = search_indexing {
        upsert = upsert.update("search_indexing", search_indexing);
    }
    db().insert(upsert).await?;
    let row = db()
        .first(select_share(Query::table("shares").index("shares_page_id_key", KeyRange::eq([page_id.as_str()]))))
        .await?;
    Ok(json!({ "share": to_share(&row.ok_or_else(|| AppError::other("the share disappeared"))?)? }).into())
}

async fn delete(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "writer", PageOptions { with_content: false, allow_deleted: true }).await?.id();
    db().delete(Delete::from("shares").index("shares_page_id_key", KeyRange::eq([page_id.as_str()]))).await?;
    empty()
}

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let space_id = ctx.param("id").to_string();
    if !is_uuid(&space_id) {
        return Err(not_found("Space"));
    }
    require_space_role(ctx.user(), &space_id, "reader").await?;
    let rows = db()
        .query(select_joined_share(
            Query::table("shares")
                .alias("sh")
                .whole()
                .join(
                    Query::table("pages")
                        .alias("p")
                        .key([col("sh.page_id")])
                        .filter(col("p.space_id").eq(space_id.as_str()).and(col("p.deleted_at").is_null())),
                )
                .order_by(col("sh.created_at").desc()),
        ))
        .await?;
    let mut list: Vec<Value> = Vec::with_capacity(rows.len());
    for row in &rows {
        let (share, page) = split_joined(row)?;
        let mut item = match share {
            Value::Object(share) => share,
            _ => Map::new(),
        };
        item.insert("page".into(), Value::Object(page));
        list.push(Value::Object(item));
    }
    Ok(Value::Array(list).into())
}

async fn public_share(ctx: &mut Ctx) -> Result<Reply> {
    let Some(share) = find_public_share(ctx.param("key")).await? else { return Err(not_found("Share")) };
    let Some(page) = load_public_page(&share.str("page_id")).await? else { return Err(not_found("Share")) };
    let mut out = Map::new();
    out.insert("share".into(), to_share(&share)?);
    out.insert("page".into(), public_page(&page, &share.str("key")).await?);
    if share.bool("include_children") {
        out.insert("tree".into(), Value::Array(shared_tree(&share.str("page_id")).await?));
    }
    Ok(Value::Object(out).into())
}

async fn public_share_page(ctx: &mut Ctx) -> Result<Reply> {
    let Some(share) = find_public_share(ctx.param("key")).await? else { return Err(not_found("Page")) };
    let key = share.str("key");
    let page = match load_public_page(ctx.param("page")).await? {
        Some(page) if share_allows_page(&key, &page.str("id")).await? => page,
        _ => return Err(not_found("Page")),
    };
    let rows = db()
        .query(select_tree_columns(
            Query::table("pages")
                .alias("p")
                .ancestors([[page.str("id")]], "parent_id")
                .stop_at(col("id").eq(share.str("page_id")))
                .order_by(Expr::Depth.desc()),
        ))
        .await?;
    let breadcrumbs: Vec<Value> = rows.iter().map(|row| Value::Object(to_tree_item(row))).collect();
    Ok(json!({ "page": public_page(&page, &key).await?, "breadcrumbs": breadcrumbs }).into())
}

async fn public_search(ctx: &mut Ctx) -> Result<Reply> {
    rate_limit("public-search", &ctx.ip, 60)?;
    let Some(share) = find_public_share(ctx.param("key")).await? else { return Err(not_found("Share")) };
    let q = Input::query(ctx).optional_string("q", min_max(0, 200))?.unwrap_or_default();
    let shared = share.str("page_id");
    let scope = if share.bool("include_children") {
        col("p.id").in_list(list_of(
            Query::table("pages")
                .descendants([[shared.as_str()]], "parent_id", "pages_parent_idx")
                .prune(col("deleted_at").is_null())
                .select("id", col("id")),
        ))
    } else {
        col("p.id").eq(shared.as_str())
    };
    let results = search_pages(SearchOptions { query: q, scope, title_only: false, limit: 20, offset: 0 }).await?;
    let list: Vec<Value> = results
        .into_iter()
        .map(|mut result| {
            result.shift_remove("space");
            Value::Object(result)
        })
        .collect();
    Ok(Value::Array(list).into())
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/pages/:id/share", handler!(state)),
        post("/pages/:id/share", handler!(create)),
        post("/pages/:id/share/delete", handler!(delete)),
        get("/spaces/:id/shares", handler!(list)),
        public_get("/public/shares/:key", handler!(public_share)),
        public_get("/public/shares/:key/pages/:page", handler!(public_share_page)),
        public_get("/public/shares/:key/search", handler!(public_search)),
    ]
}
