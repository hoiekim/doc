//! `/comments/*` and `/pages/:id/comments`: comment threads.

use hoie_database_client::{coalesce, col, now, Delete, Expr, Insert, KeyRange, Query, Update, Value as DbValue};
use serde_json::{json, Value};

use crate::auth::AuthUser;
use crate::common::ids::is_uuid;
use crate::common::text::{doc_mentioned_user_ids, doc_text};
use crate::content::validate_doc;
use crate::db::{self, db, Row};
use crate::handler;
use crate::http::{bad_request, empty, forbidden_with, get, not_found, post, read_json, AppError, Ctx, Reply, Result, Route};
use crate::jsutil::{js_slice, js_trim};
use crate::logger;
use crate::notifications::{notify, watch_page, NotifyInput};
use crate::pages::{require_page, PageAccess, PageOptions};
use crate::permissions::has_role;
use crate::realtime::hub::emit_to_page;
use crate::users::user_ref;
use crate::validate::{input, max};

const PLAIN: PageOptions = PageOptions { with_content: false, allow_deleted: false };

fn select_comment(query: Query) -> Query {
    query
        .alias("c")
        .left_join(Query::table("users").alias("a").key([col("c.author_id")]))
        .left_join(Query::table("users").alias("r").key([col("c.resolved_by")]))
        .select("id", col("c.id"))
        .select("page_id", col("c.page_id"))
        .select("parent_id", col("c.parent_id"))
        .select("author_id", col("c.author_id"))
        .select("body", col("c.body"))
        .select("quote", col("c.quote"))
        .select("anchored", col("c.anchored"))
        .select("created_at", col("c.created_at"))
        .select("edited_at", col("c.edited_at"))
        .select("resolved_at", col("c.resolved_at"))
        .select("author_user_id", col("a.id"))
        .select("author_name", col("a.name"))
        .select("author_avatar", col("a.avatar"))
        .select("resolver_id", col("r.id"))
        .select("resolver_name", col("r.name"))
        .select("resolver_avatar", col("r.avatar"))
}

fn joined_user(row: &Row, id_col: &str, name_col: &str, avatar_col: &str) -> Value {
    match row.opt_str(id_col) {
        Some(id) => user_ref(&id, &row.str(name_col), row.opt_str(avatar_col).as_deref()),
        None => Value::Null,
    }
}

fn to_comment(row: &Row) -> Value {
    json!({
        "id": row.str("id"),
        "pageId": row.str("page_id"),
        "parentId": row.opt_str("parent_id"),
        "author": joined_user(row, "author_user_id", "author_name", "author_avatar"),
        "body": row.json("body"),
        "quote": row.opt_str("quote"),
        "anchored": row.bool("anchored"),
        "createdAt": row.iso("created_at"),
        "editedAt": row.opt_iso("edited_at"),
        "resolvedAt": row.opt_iso("resolved_at"),
        "resolvedBy": joined_user(row, "resolver_id", "resolver_name", "resolver_avatar"),
    })
}

async fn load_comment(id: &str) -> Result<Row> {
    if !is_uuid(id) {
        return Err(not_found("Comment"));
    }
    db().first(select_comment(Query::table("comments").key([id]))).await?.ok_or_else(|| not_found("Comment"))
}

/// Loads a comment the user can see, with their role on its page.
async fn comment_access(user: &AuthUser, id: &str, min: &str) -> Result<(Row, PageAccess)> {
    let comment = load_comment(id).await?;
    let access = require_page(user, &comment.str("page_id"), min, PLAIN).await?;
    Ok((comment, access))
}

fn parse_body(value: Option<&Value>) -> Result<(Value, String)> {
    let body = validate_doc(value.unwrap_or(&Value::Null), "body", "doc").map_err(bad_request)?;
    let text = doc_text(Some(&body));
    if js_trim(&text).is_empty() {
        return Err(bad_request("Comment cannot be empty"));
    }
    Ok((body, text))
}

async fn send_comment_notifications(comment: Row, author_id: String, text: String) -> Result<()> {
    let excerpt = js_slice(&text, 0, Some(300));
    let page_id = comment.str("page_id");
    let comment_id = comment.str("id");
    let mentioned = notify(NotifyInput {
        kind: "comment.mention",
        recipient_ids: doc_mentioned_user_ids(Some(&comment.json("body"))).into_iter().filter(|id| is_uuid(id)).collect(),
        actor_id: Some(&author_id),
        page_id: &page_id,
        comment_id: Some(&comment_id),
        excerpt: Some(&excerpt),
    })
    .await?;
    let (kind, recipient_ids) = match comment.opt_str("parent_id") {
        Some(parent_id) => {
            let mut rows = db()
                .query(
                    Query::table("comments")
                        .key([parent_id.as_str()])
                        .filter(col("author_id").is_not_null())
                        .select("id", col("author_id")),
                )
                .await?;
            rows.extend(
                db().query(
                    Query::table("comments")
                        .index("comments_parent_idx", KeyRange::eq([parent_id.as_str()]))
                        .filter(col("author_id").is_not_null())
                        .select("id", col("author_id")),
                )
                .await?,
            );
            ("comment.reply", rows.into_iter().map(|r| r.str("id")).collect::<Vec<_>>())
        }
        None => {
            let rows = db()
                .query(
                    Query::table("watchers")
                        .index("watchers_page_idx", KeyRange::eq([page_id.as_str()]))
                        .select("id", col("user_id")),
                )
                .await?;
            ("comment.created", rows.into_iter().map(|r| r.str("id")).collect::<Vec<_>>())
        }
    };
    notify(NotifyInput {
        kind,
        recipient_ids: recipient_ids.into_iter().filter(|id| !mentioned.contains(id)).collect(),
        actor_id: Some(&author_id),
        page_id: &page_id,
        comment_id: Some(&comment_id),
        excerpt: Some(&excerpt),
    })
    .await?;
    Ok(())
}

fn comments_changed(page_id: &str) {
    emit_to_page(page_id, &json!({ "kind": "comments", "pageId": page_id }));
}

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "reader", PLAIN).await?.id();
    let rows = db()
        .query(select_comment(Query::table("comments").index("comments_page_idx", KeyRange::eq([page_id.as_str()]))))
        .await?;
    Ok(Value::Array(rows.iter().map(to_comment).collect()).into())
}

async fn create(ctx: &mut Ctx) -> Result<Reply> {
    let data = input(read_json(ctx).await?);
    let user = ctx.user().clone();
    let page_id = require_page(&user, &data.uuid("pageId")?, "writer", PLAIN).await?.id();
    let (body, text) = parse_body(data.raw("body"))?;
    let quote = data.nullable_string("quote", max(2000))?.into_option();
    let anchored = data.boolean("anchored")?.unwrap_or(false);
    let mut parent_id = data.optional_uuid("parentId")?.into_option();
    if let Some(id) = &parent_id {
        let parent = db()
            .first(
                Query::table("comments")
                    .key([id.as_str()])
                    .filter(col("page_id").eq(page_id.as_str()))
                    .columns(["id", "parent_id"]),
            )
            .await?;
        let Some(parent) = parent else { return Err(not_found("Parent comment")) };
        parent_id = Some(parent.opt_str("parent_id").unwrap_or_else(|| parent.str("id")));
    }
    let row = db()
        .insert(
            Insert::into("comments")
                .set("page_id", page_id.as_str())
                .set("parent_id", DbValue::from(parent_id.as_deref()))
                .set("author_id", user.id.as_str())
                .set("body", db::json(&body))
                .set("quote", db::opt_text(quote.as_deref()))
                .set("anchored", anchored && parent_id.is_none())
                .returning(["id"]),
        )
        .await?
        .first()
        .ok_or_else(|| AppError::other("the comment was not saved"))?;
    let comment = load_comment(&row.str("id")).await?;
    watch_page(&page_id, std::slice::from_ref(&user.id)).await?;
    comments_changed(&page_id);
    let reply = json!({ "comment": to_comment(&comment) });
    tokio::spawn(async move {
        if let Err(error) = send_comment_notifications(comment, user.id.clone(), text).await {
            logger::error("comment notifications failed", &error);
        }
    });
    Ok(reply.into())
}

async fn update(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let (comment, _) = comment_access(&user, ctx.param("id"), "reader").await?;
    if comment.opt_str("author_id").as_deref() != Some(user.id.as_str()) {
        return Err(forbidden_with("Only the author can edit a comment"));
    }
    let (body, _) = parse_body(input(read_json(ctx).await?).raw("body"))?;
    let id = comment.str("id");
    db().update(
        Update::table("comments")
            .key([id.as_str()])
            .set("body", db::json(&body))
            .set("edited_at", now())
            .set("updated_at", now()),
    )
    .await?;
    comments_changed(&comment.str("page_id"));
    Ok(json!({ "comment": to_comment(&load_comment(&id).await?) }).into())
}

async fn resolve(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let (comment, _) = comment_access(&user, ctx.param("id"), "writer").await?;
    if comment.opt_str("parent_id").is_some() {
        return Err(bad_request("Only top-level comments can be resolved"));
    }
    let resolved = input(read_json(ctx).await?).boolean("resolved")?.ok_or_else(|| bad_request("resolved is required"))?;
    let id = comment.str("id");
    let resolved_at = if resolved { coalesce([col("resolved_at"), now()]) } else { Expr::from(DbValue::Null) };
    let resolved_by = DbValue::from(resolved.then_some(user.id.as_str()));
    db().update(
        Update::table("comments")
            .key([id.as_str()])
            .set("resolved_at", resolved_at)
            .set("resolved_by", resolved_by)
            .set("updated_at", now()),
    )
    .await?;
    comments_changed(&comment.str("page_id"));
    Ok(json!({ "comment": to_comment(&load_comment(&id).await?) }).into())
}

async fn delete(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let (comment, access) = comment_access(&user, ctx.param("id"), "reader").await?;
    if comment.opt_str("author_id").as_deref() != Some(user.id.as_str()) && !has_role(access.role, "admin") {
        return Err(forbidden_with("Only the author or a space admin can delete a comment"));
    }
    db().delete(Delete::from("comments").key([comment.str("id")])).await?;
    comments_changed(&comment.str("page_id"));
    empty()
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/pages/:id/comments", handler!(list)),
        post("/comments", handler!(create)),
        post("/comments/:id/update", handler!(update)),
        post("/comments/:id/resolve", handler!(resolve)),
        post("/comments/:id/delete", handler!(delete)),
    ]
}
