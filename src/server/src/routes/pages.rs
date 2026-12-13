//! `/pages/*`: pages, their tree, content, history, trash and links.

use std::collections::{HashMap, HashSet};

use hoie_database_client::{any, coalesce, col, now, when, Delete, Expr, Insert, KeyRange, Query, Update, Value as DbValue};
use serde_json::{json, Map, Value};

use crate::common::editor::doc_schema::empty_doc;
use crate::common::ids::{is_uuid, slug_id};
use crate::common::text::doc_text;
use crate::content::validate_doc;
use crate::db::{self, begin, db, Row};
use crate::duplicate::duplicate_page;
use crate::handler;
use crate::http::{bad_request, empty, get, http_error, not_found, post, read_json, read_json_limit, AppError, Ctx, Reply, Result, Route};
use crate::jsutil::{encode_uri_component, utf16_len};
use crate::logger;
use crate::notifications::watch_page;
use crate::pages::{
    breadcrumbs, delete_page_permanently, index_page_content, is_in_subtree, page_columns, require_page, restore_page, sibling_position, to_page,
    to_tree_item, trash_page, tree_columns, PageOptions, Place,
};
use crate::permissions::{readable_space_ids, require_space_role};
use crate::realtime::collab::{refresh_open_sessions, replace_page_content, Placement, Recheck, ReplaceError};
use crate::realtime::hub::emit_to_space;
use crate::realtime::leader::is_leader;
use crate::spaces::{find_space, space_ref_json, to_space};
use crate::users::{user_ref, user_refs};
use crate::validate::{input, max, min_max, Input, Nullable, StringRule};

pub(crate) const TITLE_RULE: StringRule = min_max(0, 500);
const ICON_RULE: StringRule = max(100);
const COVER_RULE: StringRule = max(2000);
const PAGE_BODY_LIMIT: usize = 8 * 1024 * 1024;

const READER: PageOptions = PageOptions { with_content: false, allow_deleted: false };
const ALLOW_DELETED: PageOptions = PageOptions { with_content: false, allow_deleted: true };

async fn page_by_id(id: &str) -> Result<Value> {
    let row = db().first(page_columns(Query::table("pages").alias("p").key([id])).select("content", col("p.content"))).await?;
    to_page(&row.ok_or_else(|| AppError::other("the page disappeared"))?).await
}

async fn page_reply(id: &str) -> Result<Reply> {
    Ok(json!({ "page": page_by_id(id).await? }).into())
}

/// Ids of a page and all of its descendants, trashed or not.
async fn subtree_ids(page_id: &str) -> Result<Vec<String>> {
    let rows = db()
        .query(Query::table("pages").descendants([[page_id]], "parent_id", "pages_parent_idx").max_depth(1000).columns(["id"]))
        .await?;
    Ok(rows.iter().map(|r| r.str("id")).collect())
}

/// Which editors to re-check after a subtree changed.
enum Known {
    /// Work the subtree out now.
    Subtree,
    /// The subtree as it was before it was deleted; `None` re-checks every open editor.
    Ids(Option<Vec<String>>),
}

/// Open editors of a moved, trashed or restored subtree may have gained or lost
/// access. Runs after the response.
fn recheck_editors(page_id: &str, known: Known) {
    let page_id = page_id.to_string();
    tokio::spawn(async move {
        let run = async {
            let page_ids = match known {
                Known::Subtree => Some(subtree_ids(&page_id).await?),
                Known::Ids(ids) => ids,
            };
            refresh_open_sessions(Recheck { user_ids: None, page_ids }).await
        };
        if let Err(error) = run.await {
            logger::error("re-checking editor access failed", &error);
        }
    });
}

fn emit_tree(space_ids: &[&str]) {
    let mut seen: Vec<&str> = Vec::new();
    for space_id in space_ids {
        if !seen.contains(space_id) {
            seen.push(space_id);
            emit_to_space(space_id, &json!({ "kind": "tree", "spaceId": space_id }));
        }
    }
}

fn require_space_id(value: &str) -> Result<String> {
    if !is_uuid(value) {
        return Err(not_found("Space"));
    }
    Ok(value.to_lowercase())
}

fn with_space(row: &Row) -> Value {
    let mut item = to_tree_item(row);
    item.insert("space".into(), row.json("space"));
    Value::Object(item)
}

fn person(row: &Row, prefix: &str) -> Value {
    match row.opt_str(&format!("{prefix}_id")) {
        Some(id) => user_ref(&id, &row.str(&format!("{prefix}_name")), row.opt_str(&format!("{prefix}_avatar")).as_deref()),
        None => Value::Null,
    }
}

async fn space_pages(ctx: &mut Ctx) -> Result<Reply> {
    let space_id = require_space_id(ctx.param("id"))?;
    require_space_role(ctx.user(), &space_id, "reader").await?;
    let parent_id = Input::query(ctx).optional_uuid("parentId")?.into_option();
    let parent_expr = match &parent_id {
        Some(id) => Expr::from(id.as_str()),
        None => Expr::from(DbValue::Null),
    };
    let rows = db()
        .query(tree_columns(
            Query::table("pages")
                .alias("p")
                .index("pages_tree_idx", KeyRange::is([Expr::from(space_id.as_str()), parent_expr]))
                .filter(col("p.deleted_at").is_null()),
        ))
        .await?;
    Ok(Value::Array(rows.iter().map(|r| Value::Object(to_tree_item(r))).collect()).into())
}

async fn recent(ctx: &mut Ctx) -> Result<Reply> {
    let query = Input::query(ctx);
    let space_id = query.optional_uuid("spaceId")?.into_option();
    let creator_id = query.optional_uuid("creatorId")?.into_option();
    let limit = query.integer("limit", 1, 100)?.unwrap_or(20);
    let offset = query.integer("offset", 0, 100_000)?.unwrap_or(0);
    let mut q = tree_columns(
        Query::table("pages")
            .alias("p")
            .index("pages_updated_idx", KeyRange::all())
            .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
            .left_join(Query::table("users").alias("u").key([col("p.last_editor_id")]))
            .filter(col("p.space_id").in_list(readable_space_ids(&ctx.user().id))),
    )
    .select("updated_at", col("p.updated_at"))
    .select("space", space_ref_json("s"))
    .select("editor_id", col("u.id"))
    .select("editor_name", col("u.name"))
    .select("editor_avatar", col("u.avatar"))
    .offset(offset as u64)
    .limit(limit as u64);
    if let Some(space_id) = &space_id {
        q = q.filter(col("p.space_id").eq(space_id.as_str()));
    }
    if let Some(creator_id) = &creator_id {
        q = q.filter(col("p.creator_id").eq(creator_id.as_str()));
    }
    let rows = db().query(q).await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut item = to_tree_item(r);
            item.insert("space".into(), r.json("space"));
            item.insert("updatedAt".into(), Value::String(r.iso("updated_at")));
            item.insert("lastEditor".into(), person(r, "editor"));
            Value::Object(item)
        })
        .collect();
    Ok(Value::Array(list).into())
}

async fn show(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let access = require_page(&user, ctx.param("page"), "reader", PageOptions { with_content: true, allow_deleted: false }).await?;
    let space = find_space(&user.id, &access.space_id()).await?.ok_or_else(|| AppError::other("the page's space disappeared"))?;
    Ok(json!({
        "page": to_page(&access.page).await?,
        "space": to_space(&space),
        "breadcrumbs": breadcrumbs(&access.id()).await?,
        "canEdit": !access.is_deleted() && matches!(access.role, Some("writer" | "admin")),
    })
    .into())
}

async fn create(ctx: &mut Ctx) -> Result<Reply> {
    let body = input(read_json_limit(ctx, PAGE_BODY_LIMIT).await?);
    let user = ctx.user().clone();
    let space_id = body.uuid("spaceId")?;
    require_space_role(&user, &space_id, "writer").await?;
    let parent_id = body.optional_uuid("parentId")?.into_option();
    let after_id = body.optional_uuid("afterId")?.into_option();
    let title = body.nullable_string("title", TITLE_RULE)?.into_option();
    let icon = body.nullable_string("icon", ICON_RULE)?.into_option();
    let content = match body.raw("content").filter(|c| !c.is_null()) {
        Some(raw) => validate_doc(raw, "content", "doc").map_err(bad_request)?,
        None => empty_doc(),
    };
    let id = begin(async |tx| -> Result<String> {
        if let Some(parent_id) = &parent_id {
            let parent = tx
                .first(
                    Query::table("pages")
                        .key([parent_id.as_str()])
                        .filter(col("space_id").eq(space_id.as_str()))
                        .filter(col("deleted_at").is_null())
                        .columns(["id"]),
                )
                .await?;
            if parent.is_none() {
                return Err(not_found("Parent page"));
            }
        }
        let place = after_id.as_deref().map_or(Place::Last, Place::After);
        let position = sibling_position(tx, &space_id, parent_id.as_deref(), place, None).await?;
        let parent_val = parent_id.as_deref().map_or(DbValue::Null, |id| DbValue::Text(id.to_string()));
        let row = tx
            .insert(
                Insert::into("pages")
                    .set("slug_id", slug_id())
                    .set("space_id", space_id.as_str())
                    .set("parent_id", parent_val)
                    .set("position", position)
                    .set("title", db::opt_text(title.as_deref()))
                    .set("icon", db::opt_text(icon.as_deref()))
                    .set("content", db::json(&content))
                    .set("text_content", db::text(&doc_text(Some(&content))))
                    .set("creator_id", user.id.as_str())
                    .set("last_editor_id", user.id.as_str())
                    .set("contributor_ids", db::uuids(std::slice::from_ref(&user.id)))
                    .returning(["id"]),
            )
            .await?
            .first();
        let id = row.map(|r| r.str("id")).unwrap_or_default();
        index_page_content(tx, &id, &content).await?;
        Ok(id)
    })
    .await?;
    watch_page(&id, std::slice::from_ref(&user.id)).await?;
    emit_tree(&[&space_id]);
    page_reply(&id).await
}

async fn update(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let access = require_page(&user, ctx.param("id"), "writer", READER).await?;
    let (page_id, space_id) = (access.id(), access.space_id());
    let body = input(read_json(ctx).await?);
    let title = body.nullable_string("title", TITLE_RULE)?;
    let icon = body.nullable_string("icon", ICON_RULE)?;
    let cover = body.nullable_string("cover", COVER_RULE)?;
    let tree_changed = title.is_given() || icon.is_given();
    let mut upd = Update::table("pages").key([page_id.as_str()]).set("last_editor_id", user.id.as_str()).set("updated_at", now());
    if title.is_given() {
        upd = upd.set("title", db::opt_text(title.into_option().as_deref()));
    }
    if icon.is_given() {
        upd = upd.set("icon", db::opt_text(icon.into_option().as_deref()));
    }
    if cover.is_given() {
        upd = upd.set("cover", db::opt_text(cover.into_option().as_deref()));
    }
    db().update(upd).await?;
    let updated = page_by_id(&page_id).await?;
    if tree_changed {
        emit_tree(&[&space_id]);
        emit_to_space(&space_id, &json!({ "kind": "page", "pageId": page_id, "spaceId": space_id, "title": updated["title"], "icon": updated["icon"] }));
    }
    Ok(json!({ "page": updated }).into())
}

async fn replace_content(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let page_id = require_page(&user, ctx.param("id"), "writer", READER).await?.id();
    let body = read_json_limit(ctx, PAGE_BODY_LIMIT).await?;
    let content = validate_doc(body.get("content").unwrap_or(&Value::Null), "content", "doc").map_err(bad_request)?;
    let placement = match body.get("append") {
        None | Some(Value::Null | Value::Bool(false)) => Placement::Replace,
        Some(Value::Bool(true)) => Placement::Append,
        Some(_) => return Err(bad_request("append must be a boolean")),
    };
    if !is_leader() {
        return Err(http_error(503, "not_leader", "Another copy of the server runs realtime; try again"));
    }
    match replace_page_content(&page_id, &content, placement, &user.id).await {
        Ok(true) => page_reply(&page_id).await,
        Ok(false) => Err(not_found("Page")),
        Err(ReplaceError::TooLarge) => Err(bad_request("content is too large")),
        Err(ReplaceError::Invalid) => Err(bad_request("Content does not fit the document format")),
        Err(ReplaceError::FootnotesOnBoth) => Err(bad_request("Content with footnotes cannot be appended to a page that has footnotes")),
        Err(ReplaceError::Other(error)) => Err(error),
    }
}

async fn move_page(ctx: &mut Ctx) -> Result<Reply> {
    let access = require_page(ctx.user(), ctx.param("id"), "writer", READER).await?;
    let (page_id, space_id) = (access.id(), access.space_id());
    let body = input(read_json(ctx).await?);
    let parent_id = body.optional_uuid("parentId")?.into_option();
    let after_id = body.optional_uuid("afterId")?.into_option();
    begin(async |tx| -> Result<()> {
        if let Some(parent_id) = &parent_id {
            let parent = tx
                .first(
                    Query::table("pages")
                        .key([parent_id.as_str()])
                        .filter(col("space_id").eq(space_id.as_str()))
                        .filter(col("deleted_at").is_null())
                        .columns(["id"]),
                )
                .await?;
            if parent.is_none() {
                return Err(not_found("Parent page"));
            }
            if is_in_subtree(tx, &page_id, parent_id).await? {
                return Err(bad_request("A page cannot be moved under itself or its descendants"));
            }
        }
        if after_id.as_deref() == Some(page_id.as_str()) {
            return Err(bad_request("afterId cannot be the page itself"));
        }
        let place = after_id.as_deref().map_or(Place::First, Place::After);
        let position = sibling_position(tx, &space_id, parent_id.as_deref(), place, Some(&page_id)).await?;
        let parent_val = parent_id.as_deref().map_or(DbValue::Null, |id| DbValue::Text(id.to_string()));
        tx.update(Update::table("pages").key([page_id.as_str()]).set("parent_id", parent_val).set("position", position)).await?;
        Ok(())
    })
    .await?;
    emit_tree(&[&space_id]);
    page_reply(&page_id).await
}

async fn move_to_space(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let access = require_page(&user, ctx.param("id"), "writer", READER).await?;
    let (page_id, space_id) = (access.id(), access.space_id());
    let target = input(read_json(ctx).await?).uuid("spaceId")?;
    require_space_role(&user, &target, "writer").await?;
    if target != space_id {
        begin(async |tx| -> Result<()> {
            let position = sibling_position(tx, &target, None, Place::Last, None).await?;
            let subtree = tx
                .query(Query::table("pages").descendants([[page_id.as_str()]], "parent_id", "pages_parent_idx").columns(["id"]))
                .await?;
            let ids: Vec<String> = subtree.iter().map(|r| r.str("id")).collect();
            if ids.is_empty() {
                return Ok(());
            }
            tx.update(
                Update::rows(Query::table("files").index_ranges("files_page_idx", ids.iter().map(|id| KeyRange::eq([id.as_str()]))))
                    .set("space_id", target.as_str()),
            )
            .await?;
            let target_space = tx.first(Query::table("spaces").key([target.as_str()]).columns(["settings"])).await?;
            let sharing_disabled =
                target_space.and_then(|s| s.json("settings").get("sharingDisabled").and_then(Value::as_bool)).unwrap_or(false);
            if sharing_disabled {
                tx.delete(Delete::rows(
                    Query::table("shares").index_ranges("shares_page_id_key", ids.iter().map(|id| KeyRange::eq([id.as_str()]))),
                ))
                .await?;
            }
            tx.update(
                Update::rows(Query::table("pages").keys(ids.iter().map(|id| [id.as_str()])))
                    .set("space_id", target.as_str())
                    .set("parent_id", when(col("id").eq(page_id.as_str()), DbValue::Null, col("parent_id")))
                    .set("position", when(col("id").eq(page_id.as_str()), position, col("position"))),
            )
            .await?;
            Ok(())
        })
        .await?;
        emit_tree(&[&space_id, &target]);
        recheck_editors(&page_id, Known::Subtree);
    }
    page_reply(&page_id).await
}

async fn duplicate(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let access = require_page(&user, ctx.param("id"), "writer", READER).await?;
    let target = input(read_json(ctx).await?).optional_uuid("spaceId")?.into_option().unwrap_or_else(|| access.space_id());
    if target != access.space_id() {
        require_space_role(&user, &target, "writer").await?;
    }
    let id = duplicate_page(&access.page, &target, &user.id).await?;
    emit_tree(&[&target]);
    page_reply(&id).await
}

async fn trash(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let access = require_page(&user, ctx.param("id"), "writer", READER).await?;
    trash_page(&access.id(), &user.id).await?;
    emit_tree(&[&access.space_id()]);
    recheck_editors(&access.id(), Known::Subtree);
    empty()
}

async fn restore(ctx: &mut Ctx) -> Result<Reply> {
    let access = require_page(ctx.user(), ctx.param("id"), "writer", ALLOW_DELETED).await?;
    restore_page(&access.id()).await?;
    emit_tree(&[&access.space_id()]);
    recheck_editors(&access.id(), Known::Subtree);
    page_reply(&access.id()).await
}

async fn delete_permanently(ctx: &mut Ctx) -> Result<Reply> {
    let access = require_page(ctx.user(), ctx.param("id"), "admin", ALLOW_DELETED).await?;
    let affected = subtree_ids(&access.id()).await.ok();
    delete_page_permanently(&access.id()).await?;
    emit_tree(&[&access.space_id()]);
    recheck_editors(&access.id(), Known::Ids(affected));
    empty()
}

async fn trash_list(ctx: &mut Ctx) -> Result<Reply> {
    let space_id = require_space_id(ctx.param("id"))?;
    require_space_role(ctx.user(), &space_id, "reader").await?;
    let rows = db()
        .query(
            tree_columns(
                Query::table("pages")
                    .alias("p")
                    .index("pages_deleted_idx", KeyRange::eq([space_id.as_str()]))
                    .left_join(Query::table("pages").alias("parent").key([col("p.parent_id")]))
                    .left_join(Query::table("users").alias("u").key([col("p.deleted_by")]))
                    .filter(any([col("parent.id").is_null(), col("parent.deleted_at").is_null(), col("parent.deleted_at").ne(col("p.deleted_at"))])),
            )
            .select("deleted_at", col("p.deleted_at"))
            .select("deleter_id", col("u.id"))
            .select("deleter_name", col("u.name"))
            .select("deleter_avatar", col("u.avatar"))
            .order_by(col("p.deleted_at").desc())
            .order_by(col("p.id"))
            .limit(1000),
        )
        .await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut item = to_tree_item(r);
            item.insert("deletedAt".into(), Value::String(r.iso("deleted_at")));
            item.insert("deletedBy".into(), person(r, "deleter"));
            Value::Object(item)
        })
        .collect();
    Ok(Value::Array(list).into())
}

fn unique(ids: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn find_ref(refs: &[Value], id: Option<&str>) -> Value {
    id.and_then(|id| refs.iter().find(|r| r["id"] == id).cloned()).unwrap_or(Value::Null)
}

async fn versions(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "reader", READER).await?.id();
    let rows = db()
        .query(
            Query::table("page_versions")
                .index("page_versions_page_idx", KeyRange::eq([page_id.as_str()]))
                .columns(["id", "title", "created_at", "editor_id"])
                .limit(500),
        )
        .await?;
    let editors = user_refs(db(), &unique(rows.iter().filter_map(|r| r.opt_str("editor_id")))).await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.str("id"),
                "title": r.opt_str("title"),
                "editor": find_ref(&editors, r.opt_str("editor_id").as_deref()),
                "createdAt": r.iso("created_at"),
            })
        })
        .collect();
    Ok(Value::Array(list).into())
}

async fn version(ctx: &mut Ctx) -> Result<Reply> {
    let id = ctx.param("id").to_string();
    if !is_uuid(&id) {
        return Err(not_found("Version"));
    }
    let row = db()
        .first(
            Query::table("page_versions")
                .key([id.as_str()])
                .columns(["id", "page_id", "title", "icon", "content", "editor_id", "contributor_ids", "created_at"]),
        )
        .await?;
    let Some(row) = row else { return Err(not_found("Version")) };
    require_page(ctx.user(), &row.str("page_id"), "reader", READER).await?;
    let contributor_ids = row.strings("contributor_ids");
    let editor_id = row.opt_str("editor_id");
    let refs = user_refs(db(), &unique(editor_id.iter().cloned().chain(contributor_ids.iter().cloned()))).await?;
    let contributors: Vec<Value> = contributor_ids.iter().filter_map(|id| refs.iter().find(|r| r["id"] == id.as_str()).cloned()).collect();
    Ok(json!({
        "id": row.str("id"),
        "pageId": row.str("page_id"),
        "title": row.opt_str("title"),
        "icon": row.opt_str("icon"),
        "content": row.json("content"),
        "editor": find_ref(&refs, editor_id.as_deref()),
        "contributors": contributors,
        "createdAt": row.iso("created_at"),
    })
    .into())
}

async fn files(ctx: &mut Ctx) -> Result<Reply> {
    let page_id = require_page(ctx.user(), ctx.param("id"), "reader", READER).await?.id();
    let rows = db()
        .query(
            Query::table("files")
                .index("files_page_idx", KeyRange::eq([page_id.as_str()]))
                .filter(col("purpose").eq("page"))
                .columns(["id", "name", "mime", "size", "created_at", "uploader_id"])
                .order_by(col("created_at").desc())
                .limit(500),
        )
        .await?;
    let uploaders = user_refs(db(), &unique(rows.iter().filter_map(|r| r.opt_str("uploader_id")))).await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.str("id"),
                "name": r.str("name"),
                "mime": r.str("mime"),
                "size": r.i64("size"),
                "url": format!("/api/files/{}/{}", r.str("id"), encode_uri_component(&r.str("name"))),
                "uploader": find_ref(&uploaders, r.opt_str("uploader_id").as_deref()),
                "createdAt": r.iso("created_at"),
            })
        })
        .collect();
    Ok(Value::Array(list).into())
}

async fn linked(ctx: &mut Ctx, incoming: bool) -> Result<Reply> {
    let user = ctx.user().clone();
    let page_id = require_page(&user, ctx.param("id"), "reader", READER).await?.id();
    let (base, join_col) = if incoming {
        (Query::table("page_links").alias("l").index("page_links_target_idx", KeyRange::eq([page_id.as_str()])), "l.source_id")
    } else {
        (Query::table("page_links").alias("l").range(KeyRange::eq([page_id.as_str()])), "l.target_id")
    };
    let rows = db()
        .query(
            tree_columns(
                base.join(Query::table("pages").alias("p").key([col(join_col)]))
                    .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                    .filter(col("p.deleted_at").is_null())
                    .filter(col("p.space_id").in_list(readable_space_ids(&user.id))),
            )
            .select("space", space_ref_json("s"))
            .order_by(coalesce([col("p.title"), Expr::from("")]).lower())
            .order_by(col("p.id"))
            .limit(500),
        )
        .await?;
    Ok(Value::Array(rows.iter().map(with_space).collect()).into())
}

async fn backlinks(ctx: &mut Ctx) -> Result<Reply> {
    linked(ctx, true).await
}

async fn links(ctx: &mut Ctx) -> Result<Reply> {
    linked(ctx, false).await
}

async fn synced_blocks(ctx: &mut Ctx) -> Result<Reply> {
    let body = input(read_json(ctx).await?);
    let raw = match body.raw("refs") {
        Some(Value::Array(raw)) if raw.len() <= 100 => raw,
        _ => return Err(bad_request("refs must be a list of at most 100 references")),
    };
    let mut refs: Vec<(String, String)> = Vec::with_capacity(raw.len());
    for reference in raw {
        let page_id = reference.get("pageId").and_then(Value::as_str).filter(|id| is_uuid(id));
        let block_id = reference.get("blockId").and_then(Value::as_str).filter(|id| !id.is_empty() && utf16_len(id) <= 100);
        let (Some(page_id), Some(block_id)) = (page_id, block_id) else { return Err(bad_request("Each ref needs a pageId and blockId")) };
        refs.push((page_id.to_lowercase(), block_id.to_string()));
    }
    if refs.is_empty() {
        return Ok(json!([]).into());
    }
    let page_ids = unique(refs.iter().map(|(page_id, _)| page_id.clone()));
    let allowed_rows = db()
        .query(
            Query::table("pages")
                .keys(page_ids.iter().map(|id| [id.as_str()]))
                .filter(col("deleted_at").is_null())
                .filter(col("space_id").in_list(readable_space_ids(&ctx.user().id)))
                .columns(["id"]),
        )
        .await?;
    let allowed: HashSet<String> = allowed_rows.into_iter().map(|r| r.str("id")).collect();
    let allowed_refs: Vec<(&str, &str)> = refs
        .iter()
        .filter(|(page_id, _)| allowed.contains(page_id))
        .map(|(page_id, block_id)| (page_id.as_str(), block_id.as_str()))
        .collect();
    let mut contents: HashMap<(String, String), Value> = HashMap::new();
    if !allowed_refs.is_empty() {
        let block_rows = db()
            .query(
                Query::table("synced_blocks")
                    .keys(allowed_refs.iter().map(|(p, b)| [Expr::from(*p), Expr::from(db::text(b))]))
                    .columns(["page_id", "block_id", "content"]),
            )
            .await?;
        for r in block_rows {
            contents.insert((r.str("page_id"), r.str("block_id")), r.json("content"));
        }
    }
    let list: Vec<Value> = refs
        .into_iter()
        .map(|(page_id, block_id)| {
            let content = contents.get(&(page_id.clone(), block_id.clone())).cloned().unwrap_or(Value::Null);
            let mut block = Map::new();
            block.insert("pageId".into(), Value::String(page_id));
            block.insert("blockId".into(), Value::String(block_id));
            block.insert("content".into(), content);
            Value::Object(block)
        })
        .collect();
    Ok(Value::Array(list).into())
}

/// The value of an optional id field, for callers that tell "absent" from "null".
#[allow(dead_code)]
fn given(value: &Nullable<String>) -> bool {
    value.is_given()
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/spaces/:id/pages", handler!(space_pages)),
        get("/pages/recent", handler!(recent)),
        get("/pages/:page", handler!(show)),
        post("/pages", handler!(create)),
        post("/pages/:id/update", handler!(update)),
        post("/pages/:id/content", handler!(replace_content)),
        post("/pages/:id/move", handler!(move_page)),
        post("/pages/:id/move-to-space", handler!(move_to_space)),
        post("/pages/:id/duplicate", handler!(duplicate)),
        post("/pages/:id/delete", handler!(trash)),
        post("/pages/:id/restore", handler!(restore)),
        post("/pages/:id/delete-permanently", handler!(delete_permanently)),
        get("/spaces/:id/trash", handler!(trash_list)),
        get("/pages/:id/versions", handler!(versions)),
        get("/versions/:id", handler!(version)),
        get("/pages/:id/files", handler!(files)),
        get("/pages/:id/backlinks", handler!(backlinks)),
        get("/pages/:id/links", handler!(links)),
        post("/synced-blocks/lookup", handler!(synced_blocks)),
    ]
}
