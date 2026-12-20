//! Pages: loading, access checks, the tree, saving content, trash and restore.

use std::collections::HashSet;

use hoie_database_client::{
    call, col, days, excluded, exists, hours, minutes, now, scalar, seconds, when, Bound, Delete, Expr, Func, Insert, KeyRange, Query, Update,
    Value as DbValue, PRIMARY,
};
use serde_json::{json, Map, Value};

use crate::auth::AuthUser;
use crate::common::ids::{is_slug_id, is_uuid};
use crate::common::positions::key_between;
use crate::common::text::{doc_links, doc_mentioned_user_ids, doc_text};
use crate::content::synced_blocks_of;
use crate::db::{self, begin, db, Conn, Row};
use crate::http::{conflict, forbidden, not_found, Result};
use crate::jsutil::js_number_opt;
use crate::logger;
use crate::notifications::{notify, watch_page, NotifyInput};
use crate::permissions::{has_role, rank_to_role, role_rank};
use crate::storage;
use crate::users::user_refs;

fn has_children_expr(page_id: &str) -> Expr {
    exists(
        Query::table("pages")
            .alias("c")
            .index("pages_parent_idx", KeyRange::eq([col(page_id)]))
            .filter(col("c.deleted_at").is_null()),
    )
}

/// Selects the columns needed for a `TreeItem`, for a pages row aliased `p`.
pub fn tree_columns(query: Query) -> Query {
    query
        .columns(["p.id", "p.slug_id", "p.title", "p.icon", "p.parent_id", "p.space_id", "p.position", "p.is_base"])
        .select("has_children", has_children_expr("p.id"))
}

/// Selects every page column except `content` and `text_content`, for a pages row aliased `p`.
pub fn page_columns(query: Query) -> Query {
    query
        .columns([
            "p.id",
            "p.slug_id",
            "p.space_id",
            "p.parent_id",
            "p.position",
            "p.title",
            "p.icon",
            "p.cover",
            "p.doc_version",
            "p.creator_id",
            "p.last_editor_id",
            "p.contributor_ids",
            "p.created_at",
            "p.updated_at",
            "p.deleted_at",
            "p.deleted_by",
            "p.is_base",
        ])
        .select("has_children", has_children_expr("p.id"))
}

/// An item of the page tree, from a page row.
pub fn to_tree_item(row: &Row) -> Map<String, Value> {
    let mut item = Map::new();
    item.insert("id".into(), row.value("id"));
    item.insert("slugId".into(), row.value("slug_id"));
    item.insert("title".into(), row.value("title"));
    item.insert("icon".into(), row.value("icon"));
    item.insert("parentId".into(), row.value("parent_id"));
    item.insert("spaceId".into(), row.value("space_id"));
    item.insert("position".into(), row.value("position"));
    item.insert("hasChildren".into(), Value::Bool(row.has("has_children") && row.bool("has_children")));
    item.insert("isBase".into(), Value::Bool(row.has("is_base") && row.bool("is_base")));
    item
}

/// The page as the API returns it, with its people resolved.
pub async fn to_page(row: &Row) -> Result<Value> {
    let contributor_ids = row.strings("contributor_ids");
    let creator_id = row.opt_str("creator_id");
    let last_editor_id = row.opt_str("last_editor_id");
    let mut ids: Vec<String> = Vec::new();
    for id in creator_id.iter().chain(last_editor_id.iter()).chain(contributor_ids.iter()) {
        if !id.is_empty() && !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    let refs = user_refs(db(), &ids).await?;
    let find = |id: &Option<String>| id.as_ref().and_then(|id| refs.iter().find(|r| r["id"] == id.as_str()).cloned()).unwrap_or(Value::Null);
    let mut page = to_tree_item(row);
    page.insert("cover".into(), row.value("cover"));
    page.insert("content".into(), if row.has("content") { row.json("content") } else { Value::Null });
    page.insert("docVersion".into(), Value::from(row.i64("doc_version")));
    page.insert("creator".into(), find(&creator_id));
    page.insert("lastEditor".into(), find(&last_editor_id));
    let contributors: Vec<Value> = contributor_ids.iter().filter_map(|id| refs.iter().find(|r| r["id"] == id.as_str()).cloned()).collect();
    page.insert("contributors".into(), Value::Array(contributors));
    page.insert("createdAt".into(), Value::String(row.iso("created_at")));
    page.insert("updatedAt".into(), Value::String(row.iso("updated_at")));
    page.insert("deletedAt".into(), row.opt_iso("deleted_at").map_or(Value::Null, Value::String));
    Ok(Value::Object(page))
}

pub struct PageAccess {
    pub page: Row,
    pub role: Option<&'static str>,
}

impl PageAccess {
    pub fn id(&self) -> String {
        self.page.str("id")
    }

    pub fn space_id(&self) -> String {
        self.page.str("space_id")
    }

    pub fn is_deleted(&self) -> bool {
        !self.page.is_null("deleted_at")
    }
}

/// A query finding a page by id or slugId, aliased `p`.
pub fn page_ref_query(reference: &str) -> Option<Query> {
    if is_uuid(reference) {
        Some(Query::table("pages").alias("p").key([reference.to_lowercase()]))
    } else if is_slug_id(reference) {
        Some(Query::table("pages").alias("p").index("pages_slug_id_key", KeyRange::eq([reference])))
    } else {
        None
    }
}

/// Loads a page by id or slugId with the user's role in its space; `None` when it does not exist.
pub async fn find_page(user_id: &str, reference: &str, with_content: bool) -> Result<Option<PageAccess>> {
    let Some(base) = page_ref_query(reference) else { return Ok(None) };
    let mut query = page_columns(base).select("rank", role_rank("p.space_id", user_id));
    if with_content {
        query = query.select("content", col("p.content"));
    }
    let row = db().first(query).await?;
    Ok(row.map(|page| {
        let role = rank_to_role(page.opt_i64("rank"));
        PageAccess { page, role }
    }))
}

#[derive(Default, Clone, Copy)]
pub struct PageOptions {
    pub with_content: bool,
    pub allow_deleted: bool,
}

/// Resolves a page the user may access with at least `min`. Non-members get
/// 404 so page existence is not revealed; trashed pages only allow reads.
pub async fn require_page(user: &AuthUser, reference: &str, min: &str, options: PageOptions) -> Result<PageAccess> {
    let access = find_page(&user.id, reference, options.with_content).await?;
    let Some(access) = access.filter(|a| a.role.is_some()) else { return Err(not_found("Page")) };
    if !has_role(access.role, min) {
        return Err(forbidden());
    }
    if access.is_deleted() && min != "reader" && !options.allow_deleted {
        return Err(not_found("Page"));
    }
    Ok(access)
}

pub async fn can_read_page(user_id: &str, page_id: &str) -> Result<bool> {
    Ok(find_page(user_id, page_id, false).await?.is_some_and(|access| has_role(access.role, "reader")))
}

pub async fn can_edit_page(user_id: &str, page_id: &str) -> Result<bool> {
    Ok(find_page(user_id, page_id, false).await?.is_some_and(|access| !access.is_deleted() && has_role(access.role, "writer")))
}

pub struct CollabPage {
    pub content: Value,
    pub doc_version: f64,
}

pub async fn load_page_for_collab(page_id: &str) -> Result<Option<CollabPage>> {
    if !is_uuid(page_id) {
        return Ok(None);
    }
    let row = db().first(Query::table("pages").key([page_id]).columns(["content", "doc_version"])).await?;
    Ok(row.map(|row| CollabPage { content: row.json("content"), doc_version: row.i64("doc_version") as f64 }))
}

/// The stored document version, or `None` when the page is gone.
pub async fn stored_doc_version(page_id: &str) -> Result<Option<f64>> {
    let row = db().first(Query::table("pages").key([page_id]).columns(["doc_version"])).await?;
    Ok(row.map(|row| row.i64("doc_version") as f64))
}

/// Ancestors of a page from the root down, ending with the page itself.
pub async fn breadcrumbs(page_id: &str) -> Result<Vec<Value>> {
    let rows = db()
        .query(tree_columns(
            Query::table("pages")
                .alias("p")
                .ancestors([[page_id]], "parent_id")
                .max_depth(1000)
                .order_by(Expr::Depth.desc()),
        ))
        .await?;
    Ok(rows.iter().map(|row| Value::Object(to_tree_item(row))).collect())
}

/// Where a page goes among its siblings.
#[derive(Clone, Copy)]
pub enum Place<'a> {
    /// After every sibling (`afterId` undefined).
    Last,
    /// Before every sibling (`afterId` null).
    First,
    After(&'a str),
}

/// Position for a page placed among the non-deleted children of `parent_id`.
pub async fn sibling_position(conn: Conn<'_>, space_id: &str, parent_id: Option<&str>, place: Place<'_>, exclude_id: Option<&str>) -> Result<String> {
    let parent_expr = || match parent_id {
        Some(id) => Expr::from(id),
        None => Expr::from(DbValue::Null),
    };
    let active_sibling = |mut q: Query| {
        q = q.filter(col("deleted_at").is_null());
        if let Some(exclude) = exclude_id {
            q = q.filter(col("id").ne(exclude));
        }
        q
    };
    let mut low: Option<String> = None;
    let mut high: Option<String> = None;
    match place {
        Place::Last => {
            let row = conn
                .first(
                    active_sibling(
                        Query::table("pages")
                            .index("pages_tree_idx", KeyRange::is([Expr::from(space_id), parent_expr()]))
                            .reverse(),
                    )
                    .columns(["position"])
                    .limit(1),
                )
                .await?;
            low = row.and_then(|r| r.opt_str("position"));
        }
        Place::First => {
            let row = conn
                .first(
                    active_sibling(Query::table("pages").index("pages_tree_idx", KeyRange::is([Expr::from(space_id), parent_expr()])))
                        .columns(["position"])
                        .limit(1),
                )
                .await?;
            high = row.and_then(|r| r.opt_str("position"));
        }
        Place::After(after_id) => {
            let after = conn
                .first(
                    active_sibling(
                        Query::table("pages")
                            .key([after_id])
                            .filter(col("space_id").eq(space_id))
                            .filter(col("parent_id").is_not_distinct_from(parent_expr())),
                    )
                    .columns(["position"]),
                )
                .await?;
            let Some(after) = after else { return Err(not_found("Sibling page")) };
            let position = after.str("position");
            let next = conn
                .first(
                    active_sibling(Query::table("pages").index(
                        "pages_tree_idx",
                        KeyRange::within([Expr::from(space_id), parent_expr()], Bound::excluded([position.as_str()]), Bound::Unbounded).nulls(),
                    ))
                    .columns(["position"])
                    .limit(1),
                )
                .await?;
            high = next.and_then(|r| r.opt_str("position"));
            low = Some(position);
        }
    }
    key_between(low.as_deref(), high.as_deref()).map_err(|_| conflict("position_conflict", "Could not place the page between its neighbours"))
}

/// Replaces the page's outgoing links and synced blocks with those found in `content`.
pub async fn index_page_content(conn: Conn<'_>, page_id: &str, content: &Value) -> Result<()> {
    let links = doc_links(Some(content));
    conn.delete(Delete::from("page_links").range(KeyRange::eq([page_id]))).await?;
    if !links.page_ids.is_empty() || !links.slug_ids.is_empty() {
        let mut targets: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let page_ids: Vec<&str> = links.page_ids.iter().map(String::as_str).filter(|id| is_uuid(id)).collect();
        if !page_ids.is_empty() {
            let rows = conn.query(Query::table("pages").keys(page_ids.iter().map(|id| [*id])).columns(["id"])).await?;
            for row in rows {
                let id = row.str("id");
                if !id.eq_ignore_ascii_case(page_id) && seen.insert(id.clone()) {
                    targets.push(id);
                }
            }
        }
        if !links.slug_ids.is_empty() {
            let rows = conn
                .query(
                    Query::table("pages")
                        .index_ranges("pages_slug_id_key", links.slug_ids.iter().map(|s| KeyRange::eq([s.as_str()])))
                        .columns(["id"]),
                )
                .await?;
            for row in rows {
                let id = row.str("id");
                if !id.eq_ignore_ascii_case(page_id) && seen.insert(id.clone()) {
                    targets.push(id);
                }
            }
        }
        if !targets.is_empty() {
            let mut insert = Insert::into("page_links").columns(["source_id", "target_id"]).on_conflict_do_nothing();
            for target_id in &targets {
                insert = insert.values([page_id, target_id.as_str()]);
            }
            conn.insert(insert).await?;
        }
    }
    let blocks = synced_blocks_of(content);
    let block_ids: Vec<&String> = blocks.iter().map(|(id, _)| id).collect();
    let mut del = Delete::from("synced_blocks").range(KeyRange::eq([page_id]));
    if !block_ids.is_empty() {
        del = del.filter(col("block_id").not_in_list(db::texts(&block_ids)));
    }
    conn.delete(del).await?;
    if !blocks.is_empty() {
        let mut insert = Insert::into("synced_blocks")
            .columns(["page_id", "block_id", "content"])
            .on_conflict_update(PRIMARY)
            .update("content", excluded("content"))
            .update("updated_at", now())
            .update_where(col("content").is_distinct_from(excluded("content")));
        for (block_id, block_content) in &blocks {
            insert = insert.values([
                Expr::from(page_id),
                Expr::from(db::text(block_id)),
                Expr::from(db::json(&Value::Array(block_content.clone()))),
            ]);
        }
        conn.insert(insert).await?;
    }
    Ok(())
}

pub struct SaveContentInput {
    pub content: Value,
    pub doc_version: f64,
    pub editor_id: Option<String>,
    pub contributor_ids: Vec<String>,
    /// The stored version this save replaces; any other version refuses it.
    pub base_version: Option<f64>,
}

const UPDATE_NOTIFY_COOLDOWN_HOURS: i64 = 7;

enum Saved {
    Gone,
    Conflict,
    Done { previous_content: Value, space_id: String, deleted: bool },
}

/// Persists collaborative content: text, version, editors, links and synced
/// blocks; snapshots a version when the last one is old enough; notifies newly
/// mentioned users and page/space watchers. Returns false, saving nothing, when
/// the stored version isn't `base_version`. Nothing after the commit may fail:
/// the caller would retry from a version that's no longer stored, and be refused.
pub async fn save_page_content(page_id: &str, input: &SaveContentInput) -> Result<bool> {
    let mut editors: Vec<String> = Vec::new();
    for id in input.editor_id.iter().chain(input.contributor_ids.iter()) {
        if is_uuid(id) && !editors.contains(id) {
            editors.push(id.clone());
        }
    }
    let editor_id = input.editor_id.as_deref().filter(|id| is_uuid(id));
    let saved = begin(async |tx| -> Result<Saved> {
        let previous = tx.first(Query::table("pages").key([page_id]).columns(["content", "space_id", "deleted_at", "doc_version"])).await?;
        let Some(previous) = previous else { return Ok(Saved::Gone) };
        if input.base_version.is_some_and(|base| previous.i64("doc_version") as f64 != base) {
            return Ok(Saved::Conflict);
        }
        let mut upd = Update::table("pages")
            .key([page_id])
            .set("content", db::json(&input.content))
            .set("text_content", db::text(&doc_text(Some(&input.content))))
            .set("doc_version", input.doc_version as i64)
            .set("contributor_ids", call(Func::ListDistinct, [col("contributor_ids").list_concat(db::uuids(&editors))]))
            .set("updated_at", now());
        if let Some(editor_id) = editor_id {
            upd = upd.set("last_editor_id", editor_id);
        }
        tx.update(upd).await?;
        index_page_content(tx, page_id, &input.content).await?;
        let recent_version = exists(
            Query::table("page_versions")
                .alias("v")
                .index("page_versions_page_idx", KeyRange::eq([col("p.id")]))
                .filter(col("v.created_at").gt(now() - when(col("p.created_at").gt(now() - minutes(5)), seconds(60), minutes(5)))),
        );
        let latest_content = scalar(
            Query::table("page_versions")
                .alias("v")
                .index("page_versions_page_idx", KeyRange::eq([col("p.id")]))
                .columns(["v.content"])
                .limit(1),
        );
        tx.insert(
            Insert::into("page_versions")
                .columns(["page_id", "title", "icon", "content", "editor_id", "contributor_ids"])
                .from_query(
                    Query::table("pages")
                        .alias("p")
                        .key([page_id])
                        .filter(recent_version.not())
                        .filter(col("p.content").is_distinct_from(latest_content))
                        .columns(["p.id", "p.title", "p.icon", "p.content", "p.last_editor_id", "p.contributor_ids"]),
                ),
        )
        .await?;
        Ok(Saved::Done { previous_content: previous.json("content"), space_id: previous.str("space_id"), deleted: !previous.is_null("deleted_at") })
    })
    .await?;
    let (previous_content, space_id) = match saved {
        Saved::Conflict => return Ok(false),
        Saved::Gone | Saved::Done { deleted: true, .. } => return Ok(true),
        Saved::Done { previous_content, space_id, .. } => (previous_content, space_id),
    };

    let actor_id = editor_id.map(str::to_string).or_else(|| editors.first().cloned());
    let notified = async {
        watch_page(page_id, &editors).await?;
        let before = doc_mentioned_user_ids(Some(&previous_content));
        let mentioned: Vec<String> = doc_mentioned_user_ids(Some(&input.content)).into_iter().filter(|id| is_uuid(id) && !before.contains(id)).collect();
        let notified = notify(NotifyInput {
            kind: "page.mention",
            recipient_ids: mentioned,
            actor_id: actor_id.as_deref(),
            page_id,
            comment_id: None,
            excerpt: None,
        })
        .await?;
        let watcher_query = |index: &str, key: &str| {
            let not_cooled_down = exists(
                Query::table("notifications")
                    .alias("n")
                    .index("notifications_user_idx", KeyRange::eq([col("w.user_id")]))
                    .filter(col("n.page_id").eq(page_id))
                    .filter(col("n.kind").eq("page.updated"))
                    .filter(col("n.created_at").gt(now() - hours(UPDATE_NOTIFY_COOLDOWN_HOURS))),
            )
            .not();
            let mut q = Query::table("watchers")
                .alias("w")
                .index(index, KeyRange::eq([key]))
                .filter(not_cooled_down)
                .columns(["w.user_id"]);
            if !editors.is_empty() {
                q = q.filter(col("w.user_id").not_in_list(db::uuids(&editors)));
            }
            q
        };
        let page_watchers = db().query(watcher_query("watchers_page_idx", page_id)).await?;
        let space_watchers = db().query(watcher_query("watchers_space_idx", &space_id)).await?;
        let mut recipient_ids: Vec<String> = Vec::new();
        for w in page_watchers.iter().chain(space_watchers.iter()) {
            let id = w.str("user_id");
            if !notified.contains(&id) && !recipient_ids.contains(&id) {
                recipient_ids.push(id);
            }
        }
        notify(NotifyInput {
            kind: "page.updated",
            recipient_ids,
            actor_id: actor_id.as_deref(),
            page_id,
            comment_id: None,
            excerpt: None,
        })
        .await?;
        Ok::<(), crate::http::AppError>(())
    };
    if let Err(error) = notified.await {
        logger::error_with("page notifications failed", &error, json!({ "pageId": page_id }));
    }
    Ok(true)
}

/// Permanently deletes the pages found by `roots` and all their descendants, with their files.
async fn delete_subtrees(roots: Query) -> Result<i64> {
    let (keys, count) = begin(async |tx| -> Result<(Vec<String>, i64)> {
        let root_rows = tx.query(roots.columns(["id"])).await?;
        let root_ids: Vec<String> = root_rows.iter().map(|r| r.str("id")).collect();
        if root_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let subtree_rows = tx
            .query(
                Query::table("pages")
                    .descendants(root_ids.iter().map(|id| [id.as_str()]), "parent_id", "pages_parent_idx")
                    .columns(["id"]),
            )
            .await?;
        let subtree_ids: Vec<String> = subtree_rows.iter().map(|r| r.str("id")).collect();
        if subtree_ids.is_empty() {
            return Ok((Vec::new(), 0));
        }
        let removed_files = tx
            .delete(
                Delete::rows(Query::table("files").index_ranges("files_page_idx", subtree_ids.iter().map(|id| KeyRange::eq([id.as_str()]))))
                    .returning(["storage_key"]),
            )
            .await?;
        let keys: Vec<String> = removed_files.rows.iter().filter_map(|row| row.opt_str("storage_key")).filter(|key| !key.is_empty()).collect();
        tx.delete(Delete::rows(Query::table("pages").keys(subtree_ids.iter().map(|id| [id.as_str()])))).await?;
        Ok((keys, subtree_ids.len() as i64))
    })
    .await?;
    storage::remove_many(&keys).await?;
    Ok(count)
}

pub async fn delete_page_permanently(page_id: &str) -> Result<i64> {
    delete_subtrees(Query::table("pages").key([page_id])).await
}

/// Permanently removes pages that have been in the trash longer than the workspace retention.
pub async fn purge_trash() -> Result<i64> {
    let workspace = db().first(Query::table("workspace").key([1i64]).columns(["settings"])).await?;
    let days_val = js_number_opt(workspace.map(|w| w.json("settings")).as_ref().and_then(|s| s.get("trashRetentionDays")));
    let retention = if days_val.is_finite() && days_val == days_val.trunc() && days_val >= 1.0 { days_val as i64 } else { 30 };
    delete_subtrees(Query::table("pages").index("pages_deleted_at_idx", KeyRange::new(Bound::Unbounded, Bound::excluded([now() - days(retention)])))).await
}

/// Moves a page and its non-deleted descendants to the trash and removes their shares.
pub async fn trash_page(page_id: &str, user_id: &str) -> Result<()> {
    begin(async |tx| -> Result<()> {
        let root = tx.first(Query::table("pages").key([page_id]).filter(col("deleted_at").is_null()).columns(["id"])).await?;
        if root.is_none() {
            return Ok(());
        }
        let subtree = tx
            .query(
                Query::table("pages")
                    .descendants([[page_id]], "parent_id", "pages_parent_idx")
                    .prune(col("deleted_at").is_null())
                    .columns(["id"]),
            )
            .await?;
        let ids: Vec<String> = subtree.iter().map(|r| r.str("id")).collect();
        if ids.is_empty() {
            return Ok(());
        }
        tx.delete(Delete::rows(Query::table("shares").index_ranges("shares_page_id_key", ids.iter().map(|id| KeyRange::eq([id.as_str()])))))
            .await?;
        tx.update(
            Update::rows(Query::table("pages").keys(ids.iter().map(|id| [id.as_str()])))
                .set("deleted_at", now())
                .set("deleted_by", user_id),
        )
        .await?;
        Ok(())
    })
    .await
}

/// Restores a trashed page with the descendants trashed together with it. When
/// its parent is still trashed (or gone) it becomes the last root page.
pub async fn restore_page(page_id: &str) -> Result<()> {
    begin(async |tx| -> Result<()> {
        let page = tx
            .first(
                Query::table("pages")
                    .alias("p")
                    .key([page_id])
                    .left_join(Query::table("pages").alias("parent").key([col("p.parent_id")]))
                    .columns(["p.id", "p.space_id", "p.parent_id", "p.deleted_at"])
                    .select("parent_deleted_at", col("parent.deleted_at"))
                    .select("existing_parent", col("parent.id")),
            )
            .await?;
        let Some(page) = page.filter(|p| !p.is_null("deleted_at")) else { return Ok(()) };
        let deleted_at = page.opt_micros("deleted_at").unwrap_or_default();
        if !page.is_null("parent_id") && (page.is_null("existing_parent") || !page.is_null("parent_deleted_at")) {
            let position = sibling_position(tx, &page.str("space_id"), None, Place::Last, Some(page_id)).await?;
            tx.update(Update::table("pages").key([page_id]).set("parent_id", DbValue::Null).set("position", position)).await?;
        }
        tx.update(
            Update::rows(
                Query::table("pages")
                    .descendants([[page_id]], "parent_id", "pages_parent_idx")
                    .prune(col("deleted_at").eq(db::micros(deleted_at))),
            )
            .set("deleted_at", DbValue::Null)
            .set("deleted_by", DbValue::Null),
        )
        .await?;
        Ok(())
    })
    .await
}

/// True when `candidate_id` is `page_id` itself or one of its descendants.
pub async fn is_in_subtree(conn: Conn<'_>, page_id: &str, candidate_id: &str) -> Result<bool> {
    let row = conn
        .first(
            Query::table("pages")
                .ancestors([[candidate_id]], "parent_id")
                .max_depth(1000)
                .stop_at(col("id").eq(page_id))
                .filter(col("id").eq(page_id))
                .columns(["id"]),
        )
        .await?;
    Ok(row.is_some())
}
