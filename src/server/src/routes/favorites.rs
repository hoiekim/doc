//! `/favorites/*`.

use hoie_database_client::{col, count, exists, scalar, Delete, Insert, KeyRange, Query};
use serde_json::{json, Value};

use crate::db::db;
use crate::handler;
use crate::http::{bad_request, empty, get, post, read_json, Ctx, Reply, Result, Route};
use crate::pages::{require_page, to_tree_item, PageOptions};
use crate::permissions::{readable_space_ids, require_space_role, role_rank};
use crate::spaces::{space_ref_json, to_space};
use crate::validate::input;

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let user_id = ctx.user().id.clone();
    let has_children = exists(
        Query::table("pages")
            .alias("c")
            .index("pages_parent_idx", KeyRange::eq([col("p.id")]))
            .filter(col("c.deleted_at").is_null()),
    );
    let pages = db()
        .query(
            Query::table("favorites")
                .alias("f")
                .index("favorites_user_idx", KeyRange::eq([user_id.as_str()]))
                .join(
                    Query::table("pages")
                        .alias("p")
                        .key([col("f.page_id")])
                        .filter(col("p.deleted_at").is_null().and(col("p.space_id").in_list(readable_space_ids(&user_id)))),
                )
                .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                .select("id", col("p.id"))
                .select("slug_id", col("p.slug_id"))
                .select("title", col("p.title"))
                .select("icon", col("p.icon"))
                .select("parent_id", col("p.parent_id"))
                .select("space_id", col("p.space_id"))
                .select("position", col("p.position"))
                .select("is_base", col("p.is_base"))
                .select("has_children", has_children)
                .select("space", space_ref_json("s")),
        )
        .await?;
    let member_count = scalar(
        Query::table("space_members")
            .alias("sm")
            .index("space_members_space_idx", KeyRange::eq([col("s.id")]))
            .select("n", count()),
    );
    let spaces = db()
        .query(
            Query::table("favorites")
                .alias("f")
                .index("favorites_user_idx", KeyRange::eq([user_id.as_str()]))
                .join(
                    Query::table("spaces")
                        .alias("s")
                        .key([col("f.space_id")])
                        .filter(role_rank("s.id", &user_id).is_not_null()),
                )
                .select("id", col("s.id"))
                .select("name", col("s.name"))
                .select("slug", col("s.slug"))
                .select("description", col("s.description"))
                .select("icon", col("s.icon"))
                .select("settings", col("s.settings"))
                .select("created_at", col("s.created_at"))
                .select("rank", role_rank("s.id", &user_id))
                .select("member_count", member_count),
        )
        .await?;
    let pages: Vec<Value> = pages
        .iter()
        .map(|r| {
            let mut item = to_tree_item(r);
            item.insert("space".into(), r.json("space"));
            Value::Object(item)
        })
        .collect();
    Ok(json!({ "pages": pages, "spaces": spaces.iter().map(to_space).collect::<Vec<_>>() }).into())
}

async fn add(ctx: &mut Ctx) -> Result<Reply> {
    let body = input(read_json(ctx).await?);
    let user = ctx.user().clone();
    let page_id = body.optional_uuid("pageId")?.into_option();
    let space_id = body.optional_uuid("spaceId")?.into_option();
    match (page_id, space_id) {
        (Some(page_id), None) => {
            let page_id = require_page(&user, &page_id, "reader", PageOptions { with_content: false, allow_deleted: false }).await?.id();
            db().insert(
                Insert::into("favorites")
                    .set("user_id", user.id.as_str())
                    .set("page_id", page_id.as_str())
                    .on_conflict_do_nothing_on("favorites_page_key"),
            )
            .await?;
        }
        (None, Some(space_id)) => {
            require_space_role(&user, &space_id, "reader").await?;
            db().insert(
                Insert::into("favorites")
                    .set("user_id", user.id.as_str())
                    .set("space_id", space_id.as_str())
                    .on_conflict_do_nothing_on("favorites_space_key"),
            )
            .await?;
        }
        _ => return Err(bad_request("Provide either pageId or spaceId")),
    }
    empty()
}

async fn remove(ctx: &mut Ctx) -> Result<Reply> {
    let body = input(read_json(ctx).await?);
    let user_id = ctx.user().id.clone();
    let page_id = body.optional_uuid("pageId")?.into_option();
    let space_id = body.optional_uuid("spaceId")?.into_option();
    if let Some(page_id) = page_id {
        db().delete(Delete::from("favorites").index("favorites_page_key", KeyRange::eq([user_id.as_str(), page_id.as_str()]))).await?;
    } else if let Some(space_id) = space_id {
        db().delete(Delete::from("favorites").index("favorites_space_key", KeyRange::eq([user_id.as_str(), space_id.as_str()]))).await?;
    } else {
        return Err(bad_request("Provide either pageId or spaceId"));
    }
    empty()
}

pub fn routes() -> Vec<Route> {
    vec![get("/favorites", handler!(list)), post("/favorites", handler!(add)), post("/favorites/remove", handler!(remove))]
}
