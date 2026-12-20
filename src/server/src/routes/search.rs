//! `/search` and `/search/suggest`.

use hoie_database_client::{coalesce, col, Expr, KeyRange, Query};
use serde_json::{json, Value};

use crate::db::{self, db};
use crate::handler;
use crate::http::{get, Ctx, Reply, Result, Route};
use crate::pages::{to_tree_item, tree_columns};
use crate::permissions::readable_space_ids;
use crate::search::{escape_like, search_pages, SearchOptions};
use crate::spaces::space_ref_json;
use crate::users::{to_user, UserRow};
use crate::validate::{min_max, Input};

async fn search(ctx: &mut Ctx) -> Result<Reply> {
    let query = Input::query(ctx);
    let q = query.optional_string("q", min_max(0, 500))?.unwrap_or_default();
    let space_id = query.optional_uuid("spaceId")?.into_option();
    let mut scope = col("p.space_id").in_list(readable_space_ids(&ctx.user().id));
    if let Some(space_id) = &space_id {
        scope = scope.and(col("p.space_id").eq(space_id.as_str()));
    }
    let title_only = query.boolean("titleOnly")?.unwrap_or(false);
    let limit = query.integer("limit", 1, 50)?.unwrap_or(20);
    let offset = query.integer("offset", 0, 10_000)?.unwrap_or(0);
    let results = search_pages(SearchOptions { query: q, scope, title_only, limit, offset }).await?;
    Ok(Value::Array(results.into_iter().map(Value::Object).collect()).into())
}

async fn suggest(ctx: &mut Ctx) -> Result<Reply> {
    let query = Input::query(ctx);
    let q = query.optional_string("q", min_max(0, 100))?.unwrap_or_default().to_lowercase();
    let space_id = query.optional_uuid("spaceId")?.into_option();
    let limit = query.integer("limit", 1, 25)?.unwrap_or(10);
    let want_users = query.boolean("users")?.unwrap_or(!query.has("pages"));
    let want_pages = query.boolean("pages")?.unwrap_or(!query.has("users"));
    let contains = format!("%{}%", escape_like(&q));
    let prefix = format!("{}%", escape_like(&q));
    let viewer = ctx.user().id.clone();
    let users = if want_users {
        db().query(
            Query::table("users")
                .alias("u")
                .whole()
                .filter(col("u.deactivated_at").is_null())
                .filter(col("u.name").lower().like(db::text(&contains)).or(col("u.email").lower().like(db::text(&contains))))
                .order_by(col("u.name").lower().like(db::text(&prefix)).desc())
                .order_by(col("u.name").lower())
                .order_by(col("u.id"))
                .limit(limit as u64),
        )
        .await?
    } else {
        Vec::new()
    };
    let pages = if want_pages {
        let title_lower = || coalesce([col("p.title"), Expr::from("")]).lower();
        let mut q = tree_columns(
            Query::table("pages")
                .alias("p")
                .index("pages_updated_idx", KeyRange::all())
                .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                .filter(col("p.space_id").in_list(readable_space_ids(&viewer)))
                .filter(title_lower().like(db::text(&contains))),
        )
        .select("space", space_ref_json("s"))
        .order_by(title_lower().like(db::text(&prefix)).desc())
        .order_by(col("p.updated_at").desc())
        .order_by(col("p.id"))
        .limit(limit as u64);
        if let Some(space_id) = &space_id {
            q = q.filter(col("p.space_id").eq(space_id.as_str()));
        }
        db().query(q).await?
    } else {
        Vec::new()
    };
    let users: Vec<Value> = users.iter().map(|row| Value::Object(to_user(&UserRow::from_row(row), Some(&viewer)))).collect();
    let pages: Vec<Value> = pages
        .iter()
        .map(|row| {
            let mut item = to_tree_item(row);
            item.insert("space".into(), row.json("space"));
            Value::Object(item)
        })
        .collect();
    Ok(json!({ "users": users, "pages": pages }).into())
}

pub fn routes() -> Vec<Route> {
    vec![get("/search", handler!(search)), get("/search/suggest", handler!(suggest))]
}
