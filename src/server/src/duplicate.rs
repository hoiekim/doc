//! Duplicating a page and its subtree, within a space or into another one.

use std::collections::{HashMap, HashSet};

use hoie_database_client::{col, now, Expr, Insert, KeyRange, Query, Update, Value as DbValue};
use serde_json::Value;

use crate::common::ids::{is_uuid, slug_id, uuid};
use crate::common::text::{doc_links, doc_text};
use crate::content::{rewrite_file_refs, strip_comment_marks, synced_blocks_of};
use crate::db::{self, begin, db, Row};
use crate::http::{http_error, AppError, Result};
use crate::jsutil::{js_json, js_slice, parse_json};
use crate::pages::{sibling_position, Place};
use crate::storage::{self, file_storage_key};

const MAX_PAGES: usize = 2000;
const INSERT_BATCH: usize = 50;

/// Points inline base embeds at the copies of their pages.
fn remap_base_embeds(node: &mut Value, page_ids: &HashMap<String, String>) {
    if node.get("type").and_then(Value::as_str) == Some("base") {
        let mapped = node.get("attrs").and_then(|a| a.get("pageId")).and_then(Value::as_str).and_then(|id| page_ids.get(id)).cloned();
        if let Some(mapped) = mapped {
            node["attrs"]["pageId"] = Value::String(mapped);
        }
    }
    if let Some(Value::Array(content)) = node.get_mut("content") {
        for child in content {
            remap_base_embeds(child, page_ids);
        }
    }
}

/// Copies a page and its non-deleted descendants into `target_space_id` with
/// new ids, a `Copy of ` root title, comment marks removed and uploaded files
/// duplicated. Returns the new root page id.
pub async fn duplicate_page(source: &Row, target_space_id: &str, user_id: &str) -> Result<String> {
    let source_id = source.str("id");
    let pages = db()
        .query(
            Query::table("pages")
                .descendants([[source_id.as_str()]], "parent_id", "pages_parent_idx")
                .prune(col("deleted_at").is_null())
                .max_depth(1000)
                .columns(["id", "parent_id", "position", "title", "icon", "cover", "content", "is_base"])
                .order_by(Expr::Depth)
                .order_by(col("position"))
                .limit((MAX_PAGES + 1) as u64),
        )
        .await?;
    if pages.len() > MAX_PAGES {
        return Err(http_error(413, "too_large", format!("Cannot duplicate more than {MAX_PAGES} pages at once")));
    }

    let page_ids: HashMap<String, String> = pages.iter().map(|p| (p.str("id"), uuid())).collect();
    let old_page_ids: Vec<String> = pages.iter().map(|p| p.str("id")).collect();
    let files = if old_page_ids.is_empty() {
        Vec::new()
    } else {
        db().query(
            Query::table("files")
                .index_ranges("files_page_idx", old_page_ids.iter().map(|id| KeyRange::eq([id.as_str()])))
                .filter(col("purpose").eq("page"))
                .columns(["id", "page_id", "name", "mime", "size", "storage_key"]),
        )
        .await?
    };
    let file_ids: HashMap<String, String> = files.iter().map(|f| (f.str("id"), uuid())).collect();

    let mut copied: Vec<String> = Vec::new();
    let outcome = copy_into(source, target_space_id, user_id, &pages, &page_ids, &files, &file_ids, &mut copied).await;
    if outcome.is_err() {
        // Nothing of a failed copy is kept.
        let _ = storage::remove_many(&copied).await;
    }
    outcome
}

struct FileCopy {
    id: String,
    page_id: String,
    name: String,
    mime: String,
    size: i64,
    storage_key: String,
}

struct PageCopy {
    id: String,
    slug_id: String,
    parent_id: Option<String>,
    position: String,
    title: Option<String>,
    icon: Option<String>,
    cover: Option<String>,
    content: Option<Value>,
    text_content: String,
    is_base: bool,
    link_page_ids: Vec<String>,
    link_slug_ids: Vec<String>,
    synced: Vec<(String, Vec<Value>)>,
}

#[allow(clippy::too_many_arguments)]
async fn copy_into(
    source: &Row,
    target_space_id: &str,
    user_id: &str,
    pages: &[Row],
    page_ids: &HashMap<String, String>,
    files: &[Row],
    file_ids: &HashMap<String, String>,
    copied: &mut Vec<String>,
) -> Result<String> {
    let mut file_rows: Vec<FileCopy> = Vec::new();
    for file in files {
        let id = file_ids[&file.str("id")].clone();
        let key = file_storage_key(&id, &file.str("name"));
        storage::copy(&file.str("storage_key"), &key).await?;
        copied.push(key.clone());
        file_rows.push(FileCopy {
            id,
            page_id: page_ids[&file.str("page_id")].clone(),
            name: file.str("name"),
            mime: file.str("mime"),
            size: file.i64("size"),
            storage_key: key,
        });
    }

    let mut rows: Vec<PageCopy> = Vec::with_capacity(pages.len());
    for (index, page) in pages.iter().enumerate() {
        let content = page.opt_json("content").filter(|c| !c.is_null()).map(|content| {
            let mut rewritten = rewrite_file_refs(
                &strip_comment_marks(&content),
                &|parsed, _| file_ids.get(&parsed.file_id).map(|id| format!("/api/files/{id}{}{}", parsed.rest, parsed.suffix)),
                Some(file_ids),
            );
            remap_base_embeds(&mut rewritten, page_ids);
            rewritten
        });
        let links = doc_links(content.as_ref());
        let title = page.opt_str("title");
        let title = if index == 0 { Some(js_slice(&format!("Copy of {}", title.as_deref().unwrap_or("Untitled")), 0, Some(500))) } else { title };
        let parent_id = if index == 0 { None } else { page.opt_str("parent_id").and_then(|id| page_ids.get(&id).cloned()) };
        let synced = content.as_ref().map(synced_blocks_of).unwrap_or_default();
        let text_content = doc_text(content.as_ref());
        rows.push(PageCopy {
            id: page_ids[&page.str("id")].clone(),
            slug_id: slug_id(),
            parent_id,
            position: page.str("position"),
            title,
            icon: page.opt_str("icon"),
            cover: page.opt_str("cover"),
            content,
            text_content,
            is_base: page.bool("is_base"),
            link_page_ids: links.page_ids.into_iter().filter(|id| is_uuid(id)).collect(),
            link_slug_ids: links.slug_ids,
            synced,
        });
    }

    let source_id = source.str("id");
    let same_space = target_space_id == source.str("space_id");
    let root_parent = if same_space { source.opt_str("parent_id") } else { None };
    let bases: Vec<(String, String)> = pages.iter().filter(|p| p.bool("is_base")).map(|p| (p.str("id"), page_ids[&p.str("id")].clone())).collect();
    begin(async |tx| -> Result<String> {
        let place = if same_space { Place::After(&source_id) } else { Place::Last };
        let position = sibling_position(tx, target_space_id, root_parent.as_deref(), place, None).await?;
        rows[0].parent_id = root_parent.clone();
        rows[0].position = position;
        let root_id = rows[0].id.clone();

        for chunk in rows.chunks(INSERT_BATCH) {
            let mut insert = Insert::into("pages").columns([
                "id",
                "slug_id",
                "space_id",
                "parent_id",
                "position",
                "title",
                "icon",
                "cover",
                "content",
                "text_content",
                "creator_id",
                "last_editor_id",
                "contributor_ids",
                "is_base",
            ]);
            for copy in chunk {
                let parent_val = copy.parent_id.as_deref().map_or(DbValue::Null, |id| DbValue::Text(id.to_string()));
                let content_val = copy.content.as_ref().map_or(DbValue::Null, db::json);
                insert = insert.values([
                    Expr::from(copy.id.as_str()),
                    Expr::from(copy.slug_id.as_str()),
                    Expr::from(target_space_id),
                    Expr::from(parent_val),
                    Expr::from(copy.position.as_str()),
                    Expr::from(db::opt_text(copy.title.as_deref())),
                    Expr::from(db::opt_text(copy.icon.as_deref())),
                    Expr::from(db::opt_text(copy.cover.as_deref())),
                    Expr::from(content_val),
                    Expr::from(db::text(&copy.text_content)),
                    Expr::from(user_id),
                    Expr::from(user_id),
                    Expr::from(db::uuids(&[user_id])),
                    Expr::from(copy.is_base),
                ]);
            }
            tx.insert(insert).await?;
        }

        if !bases.is_empty() {
            for (old_id, new_id) in &bases {
                tx.insert(
                    Insert::into("base_properties")
                        .columns(["page_id", "id", "name", "type", "options", "is_primary", "position"])
                        .from_query(
                            Query::table("base_properties")
                                .range(KeyRange::eq([old_id.as_str()]))
                                .select("page_id", Expr::from(new_id.as_str()))
                                .columns(["id", "name", "type", "options", "is_primary", "position"]),
                        ),
                )
                .await?;
                tx.insert(
                    Insert::into("base_rows")
                        .columns(["page_id", "cells", "position", "creator_id", "last_editor_id", "created_at", "updated_at"])
                        .from_query(
                            Query::table("base_rows")
                                .index("base_rows_order_idx", KeyRange::eq([old_id.as_str()]))
                                .select("page_id", Expr::from(new_id.as_str()))
                                .columns(["cells", "position", "creator_id"])
                                .select("last_editor_id", Expr::from(user_id))
                                .columns(["created_at"])
                                .select("updated_at", now()),
                        ),
                )
                .await?;
                tx.insert(
                    Insert::into("base_views")
                        .columns(["page_id", "name", "type", "config", "position", "creator_id"])
                        .from_query(
                            Query::table("base_views")
                                .index("base_views_page_idx", KeyRange::eq([old_id.as_str()]))
                                .select("page_id", Expr::from(new_id.as_str()))
                                .columns(["name", "type", "config", "position"])
                                .select("creator_id", Expr::from(user_id)),
                        ),
                )
                .await?;
            }
            if !file_ids.is_empty() {
                // File cells point at the copied files (ids and URLs).
                let holding = tx
                    .query(
                        Query::table("base_rows")
                            .index_ranges("base_rows_order_idx", bases.iter().map(|(_, new_id)| KeyRange::eq([new_id.as_str()])))
                            .columns(["id", "cells"]),
                    )
                    .await?;
                for row in &holding {
                    let original = js_json(&row.json("cells"));
                    if !file_ids.keys().any(|old| original.contains(old.as_str())) {
                        continue;
                    }
                    let mut text = original;
                    for (old, new) in file_ids {
                        text = text.replace(old.as_str(), new);
                    }
                    let cells = parse_json(text.as_bytes()).map_err(AppError::other)?;
                    tx.update(Update::table("base_rows").key([row.str("id").as_str()]).set("cells", db::json(&cells))).await?;
                }
            }
        }

        if !file_rows.is_empty() {
            for chunk in file_rows.chunks(INSERT_BATCH) {
                let mut insert =
                    Insert::into("files").columns(["id", "purpose", "page_id", "space_id", "uploader_id", "name", "mime", "size", "storage_key"]);
                for file in chunk {
                    insert = insert.values([
                        Expr::from(file.id.as_str()),
                        Expr::from("page"),
                        Expr::from(file.page_id.as_str()),
                        Expr::from(target_space_id),
                        Expr::from(user_id),
                        Expr::from(db::text(&file.name)),
                        Expr::from(db::text(&file.mime)),
                        Expr::from(file.size),
                        Expr::from(db::text(&file.storage_key)),
                    ]);
                }
                tx.insert(insert).await?;
            }
        }

        let mut all_link_ids: Vec<&str> = Vec::new();
        let mut all_link_slugs: Vec<&str> = Vec::new();
        for copy in &rows {
            for id in &copy.link_page_ids {
                if !all_link_ids.contains(&id.as_str()) {
                    all_link_ids.push(id.as_str());
                }
            }
            for slug in &copy.link_slug_ids {
                if !all_link_slugs.contains(&slug.as_str()) {
                    all_link_slugs.push(slug.as_str());
                }
            }
        }
        if !all_link_ids.is_empty() || !all_link_slugs.is_empty() {
            let mut existing_ids: HashSet<String> = HashSet::new();
            if !all_link_ids.is_empty() {
                for r in tx.query(Query::table("pages").keys(all_link_ids.iter().map(|id| [*id])).columns(["id"])).await? {
                    existing_ids.insert(r.str("id"));
                }
            }
            let mut by_slug: HashMap<String, String> = HashMap::new();
            if !all_link_slugs.is_empty() {
                for r in tx
                    .query(
                        Query::table("pages")
                            .index_ranges("pages_slug_id_key", all_link_slugs.iter().map(|s| KeyRange::eq([*s])))
                            .columns(["id", "slug_id"]),
                    )
                    .await?
                {
                    by_slug.insert(r.str("slug_id"), r.str("id"));
                }
            }
            let mut link_pairs: Vec<(&str, String)> = Vec::new();
            for copy in &rows {
                let mut targets: HashSet<String> = HashSet::new();
                for id in &copy.link_page_ids {
                    let lower = id.to_lowercase();
                    if existing_ids.contains(&lower) && lower != copy.id && targets.insert(lower.clone()) {
                        link_pairs.push((copy.id.as_str(), lower));
                    }
                }
                for slug in &copy.link_slug_ids {
                    if let Some(target_id) = by_slug.get(slug) {
                        if target_id != &copy.id && targets.insert(target_id.clone()) {
                            link_pairs.push((copy.id.as_str(), target_id.clone()));
                        }
                    }
                }
            }
            for chunk in link_pairs.chunks(INSERT_BATCH) {
                let mut insert = Insert::into("page_links").columns(["source_id", "target_id"]).on_conflict_do_nothing();
                for (source_id, target_id) in chunk {
                    insert = insert.values([*source_id, target_id.as_str()]);
                }
                tx.insert(insert).await?;
            }
        }

        let synced_rows: Vec<(&str, &str, &Vec<Value>)> =
            rows.iter().flat_map(|copy| copy.synced.iter().map(|(block_id, content)| (copy.id.as_str(), block_id.as_str(), content))).collect();
        for chunk in synced_rows.chunks(INSERT_BATCH) {
            let mut insert = Insert::into("synced_blocks").columns(["page_id", "block_id", "content"]).on_conflict_do_nothing();
            for (page_id, block_id, content) in chunk {
                insert = insert.values([
                    Expr::from(*page_id),
                    Expr::from(db::text(block_id)),
                    Expr::from(db::json(&Value::Array((*content).clone()))),
                ]);
            }
            tx.insert(insert).await?;
        }

        for chunk in rows.chunks(INSERT_BATCH) {
            let mut insert = Insert::into("watchers").columns(["user_id", "page_id"]).on_conflict_do_nothing_on("watchers_page_key");
            for copy in chunk {
                insert = insert.values([user_id, copy.id.as_str()]);
            }
            tx.insert(insert).await?;
        }
        Ok(root_id)
    })
    .await
}
