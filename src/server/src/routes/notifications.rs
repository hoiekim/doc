//! `/notifications/*`.

use hoie_database_client::{col, count, exists, list_of, now, KeyRange, Query, Update};
use serde_json::{json, Value};

use crate::db::db;
use crate::handler;
use crate::http::{bad_request, empty, get, post, read_json, Ctx, Reply, Result, Route};
use crate::users::user_ref;
use crate::validate::{input, Input};

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let query = Input::query(ctx);
    let limit = query.integer("limit", 1, 100)?.unwrap_or(30);
    let offset = query.integer("offset", 0, 100_000)?.unwrap_or(0);
    let unread_only = query.boolean("unread")?.unwrap_or(false);
    let user_id = ctx.user().id.clone();
    let can_read_page = exists(
        Query::table("space_members")
            .alias("sm")
            .index("space_members_space_idx", KeyRange::eq([col("p.space_id")]))
            .filter(
                col("sm.user_id").eq(user_id.as_str()).or(col("sm.group_id").in_list(list_of(
                    Query::table("group_members")
                        .alias("gm")
                        .index("group_members_user_idx", KeyRange::eq([user_id.as_str()]))
                        .columns(["group_id"]),
                ))),
            ),
    );
    let mut q = Query::table("notifications")
        .alias("n")
        .index("notifications_user_idx", KeyRange::eq([user_id.as_str()]))
        .left_join(Query::table("users").alias("a").key([col("n.actor_id")]))
        .left_join(
            Query::table("pages")
                .alias("p")
                .key([col("n.page_id")])
                .filter(col("p.deleted_at").is_null().and(can_read_page)),
        )
        .left_join(Query::table("spaces").alias("s").key([col("p.space_id")]))
        .left_join(Query::table("comments").alias("c").key([col("n.comment_id")]));
    if unread_only {
        q = q.filter(col("n.read_at").is_null());
    }
    let rows = db()
        .query(
            q.offset(offset as u64)
                .limit(limit as u64)
                .select("id", col("n.id"))
                .select("kind", col("n.kind"))
                .select("data", col("n.data"))
                .select("created_at", col("n.created_at"))
                .select("read_at", col("n.read_at"))
                .select("actor_user_id", col("a.id"))
                .select("actor_name", col("a.name"))
                .select("actor_avatar", col("a.avatar"))
                .select("page_id", col("p.id"))
                .select("page_slug_id", col("p.slug_id"))
                .select("page_title", col("p.title"))
                .select("page_icon", col("p.icon"))
                .select("page_space_id", col("p.space_id"))
                .select("space_slug", col("s.slug"))
                .select("comment_id", col("c.id"))
                .select("comment_parent_id", col("c.parent_id")),
        )
        .await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            let actor = match r.opt_str("actor_user_id") {
                Some(id) => user_ref(&id, &r.str("actor_name"), r.opt_str("actor_avatar").as_deref()),
                None => Value::Null,
            };
            let page_id = r.opt_str("page_id");
            let page = match &page_id {
                Some(id) => json!({
                    "id": id,
                    "slugId": r.str("page_slug_id"),
                    "title": r.value("page_title"),
                    "icon": r.value("page_icon"),
                    "spaceId": r.str("page_space_id"),
                    "spaceSlug": r.value("space_slug"),
                }),
                None => Value::Null,
            };
            let comment = match (r.opt_str("comment_id"), &page_id) {
                (Some(id), Some(_)) => json!({ "id": id, "parentId": r.value("comment_parent_id") }),
                _ => Value::Null,
            };
            json!({
                "id": r.str("id"),
                "kind": r.str("kind"),
                "actor": actor,
                "page": page,
                "comment": comment,
                "data": r.opt_json("data").filter(|data| !data.is_null()).unwrap_or_else(|| json!({})),
                "createdAt": r.iso("created_at"),
                "readAt": r.opt_iso("read_at"),
            })
        })
        .collect();
    Ok(Value::Array(list).into())
}

async fn unread_count(ctx: &mut Ctx) -> Result<Reply> {
    let row = db()
        .first(
            Query::table("notifications")
                .index("notifications_user_idx", KeyRange::eq([ctx.user().id.as_str()]))
                .filter(col("read_at").is_null())
                .select("count", count()),
        )
        .await?;
    Ok(json!({ "count": row.map_or(0, |r| r.i64("count")) }).into())
}

async fn read(ctx: &mut Ctx) -> Result<Reply> {
    let ids = input(read_json(ctx).await?).uuids("ids", 500)?.ok_or_else(|| bad_request("ids is required"))?;
    if !ids.is_empty() {
        db().update(
            Update::rows(
                Query::table("notifications")
                    .keys(ids.iter().map(|id| [id.as_str()]))
                    .filter(col("user_id").eq(ctx.user().id.as_str()).and(col("read_at").is_null())),
            )
            .set("read_at", now()),
        )
        .await?;
    }
    empty()
}

async fn read_all(ctx: &mut Ctx) -> Result<Reply> {
    db().update(
        Update::table("notifications")
            .index("notifications_user_idx", KeyRange::eq([ctx.user().id.as_str()]))
            .filter(col("read_at").is_null())
            .set("read_at", now()),
    )
    .await?;
    empty()
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/notifications", handler!(list)),
        get("/notifications/unread-count", handler!(unread_count)),
        post("/notifications/read", handler!(read)),
        post("/notifications/read-all", handler!(read_all)),
    ]
}
