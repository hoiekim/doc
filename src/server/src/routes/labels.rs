//! `/labels/*` and `/pages/:id/labels`.

use std::sync::OnceLock;

use hoie_database_client::{col, count, exists, like_escape, val, Delete, Insert, KeyRange, Query};
use regex::Regex;
use serde_json::{json, Value};

use crate::common::ids::is_uuid;
use crate::db::{self, begin, db};
use crate::handler;
use crate::http::{bad_request, empty, get, not_found, post, read_json, Ctx, Reply, Result, Route};
use crate::jsutil::{js_trim, take_chars};
use crate::pages::{require_page, to_tree_item, PageOptions};
use crate::permissions::readable_space_ids;
use crate::spaces::space_ref_json;
use crate::validate::{input, max, min_max, Input, JS_SPACE};

const PLAIN: PageOptions = PageOptions { with_content: false, allow_deleted: false };

/// Trimmed, lower-cased, whitespace runs become `-`.
pub fn normalize_label(name: &str) -> String {
    static SPACES: OnceLock<Regex> = OnceLock::new();
    let spaces = SPACES.get_or_init(|| Regex::new(&format!("[{JS_SPACE}]+")).expect("space pattern"));
    let lowered = js_trim(name).to_lowercase();
    let dashed = spaces.replace_all(&lowered, "-");
    take_chars(&dashed, 50).trim_end_matches('-').to_string()
}

async fn page_labels(page_id: &str) -> Result<Reply> {
    let rows = db()
        .query(
            Query::table("page_labels")
                .alias("pl")
                .range(KeyRange::eq([page_id]))
                .join(Query::table("labels").alias("l").key([col("pl.label_id")]))
                .columns(["l.id", "l.name"])
                .order_by(col("l.name")),
        )
        .await?;
    Ok(Value::Array(rows.iter().map(|r| json!({ "id": r.str("id"), "name": r.str("name") })).collect()).into())
}

async fn list_for_page(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "reader", PLAIN).await?.id();
    page_labels(&page_id).await
}

async fn add(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "writer", PLAIN).await?.id();
    let given = input(read_json(ctx).await?).strings("names", 25, max(100))?.unwrap_or_default();
    let mut names: Vec<String> = Vec::new();
    for name in given.iter().map(|name| normalize_label(name)) {
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        return Err(bad_request("names is required"));
    }
    begin(async |tx| -> Result<()> {
        let mut insert_labels = Insert::into("labels").columns(["name"]).on_conflict_do_nothing_on("labels_name_key");
        for name in &names {
            insert_labels = insert_labels.values([db::text(name)]);
        }
        tx.insert(insert_labels).await?;
        let source = Query::table("labels")
            .index_ranges("labels_name_key", names.iter().map(|n| KeyRange::eq([db::text(n)])))
            .select("page_id", val(page_id.as_str()))
            .select("label_id", col("id"));
        tx.insert(Insert::into("page_labels").columns(["page_id", "label_id"]).from_query(source).on_conflict_do_nothing()).await?;
        Ok(())
    })
    .await?;
    page_labels(&page_id).await
}

async fn remove(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "writer", PLAIN).await?.id();
    let label_id = input(read_json(ctx).await?).uuid("labelId")?;
    db().delete(Delete::from("page_labels").key([page_id.as_str(), label_id.as_str()])).await?;
    let still_used = exists(Query::table("page_labels").index("page_labels_label_idx", KeyRange::eq([col("l.id")])).limit(1));
    db().delete(Delete::rows(Query::table("labels").alias("l").key([label_id.as_str()]).filter(still_used.not()))).await?;
    empty()
}

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let q = normalize_label(&Input::query(ctx).optional_string("query", min_max(0, 100))?.unwrap_or_default());
    let mut query = Query::table("labels")
        .alias("l")
        .whole()
        .join(Query::table("page_labels").alias("pl").index("page_labels_label_idx", KeyRange::eq([col("l.id")])))
        .join(
            Query::table("pages")
                .alias("p")
                .key([col("pl.page_id")])
                .filter(col("p.deleted_at").is_null().and(col("p.space_id").in_list(readable_space_ids(&ctx.user().id)))),
        );
    if !q.is_empty() {
        let like = format!("%{}%", like_escape(&q));
        query = query.filter(col("l.name").like(db::text(&like)));
    }
    let rows = db()
        .query(
            query
                .group_by([col("l.id"), col("l.name")])
                .select("id", col("l.id"))
                .select("name", col("l.name"))
                .select("page_count", count())
                .order_by(count().desc())
                .order_by(col("l.name"))
                .limit(200),
        )
        .await?;
    let list: Vec<Value> = rows.iter().map(|r| json!({ "id": r.str("id"), "name": r.str("name"), "pageCount": r.i64("page_count") })).collect();
    Ok(Value::Array(list).into())
}

async fn pages(ctx: &mut Ctx) -> Result<Reply> {
    let id = ctx.param("id").to_string();
    if !is_uuid(&id) {
        return Err(not_found("Label"));
    }
    let has_children = exists(
        Query::table("pages")
            .alias("c")
            .index("pages_parent_idx", KeyRange::eq([col("p.id")]))
            .filter(col("c.deleted_at").is_null())
            .limit(1),
    );
    let rows = db()
        .query(
            Query::table("page_labels")
                .alias("pl")
                .index("page_labels_label_idx", KeyRange::eq([id.as_str()]))
                .join(
                    Query::table("pages")
                        .alias("p")
                        .key([col("pl.page_id")])
                        .filter(col("p.deleted_at").is_null().and(col("p.space_id").in_list(readable_space_ids(&ctx.user().id)))),
                )
                .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                .columns(["p.id", "p.slug_id", "p.title", "p.icon", "p.parent_id", "p.space_id", "p.position", "p.is_base"])
                .select("has_children", has_children)
                .select("space", space_ref_json("s"))
                .order_by(col("p.updated_at").desc())
                .order_by(col("p.id"))
                .limit(500),
        )
        .await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut item = to_tree_item(r);
            item.insert("space".into(), r.json("space"));
            Value::Object(item)
        })
        .collect();
    Ok(Value::Array(list).into())
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/pages/:id/labels", handler!(list_for_page)),
        post("/pages/:id/labels", handler!(add)),
        post("/pages/:id/labels/remove", handler!(remove)),
        get("/labels", handler!(list)),
        get("/labels/:id/pages", handler!(pages)),
    ]
}
