//! Public shares: a page, and optionally its subpages, at a public link.

use hoie_database_client::{coalesce, col, scalar, val, Expr, KeyRange, Query, Type};
use serde_json::{json, Value};

use crate::common::text::try_encoded_title_slug;
use crate::config::config;
use crate::db::{db, Row};
use crate::http::{AppError, Result};

/// Selects shares (aliased `sh`) joined to their page (`sp`) so the public URL can be built.
pub fn select_share(query: Query) -> Query {
    query
        .alias("sh")
        .join(Query::table("pages").alias("sp").key([col("sh.page_id")]))
        .select("id", col("sh.id"))
        .select("key", col("sh.key"))
        .select("page_id", col("sh.page_id"))
        .select("include_children", col("sh.include_children"))
        .select("search_indexing", col("sh.search_indexing"))
        .select("created_at", col("sh.created_at"))
        .select("page_title", col("sp.title"))
        .select("page_slug_id", col("sp.slug_id"))
}

/// The parts of a share and its page that make up the `Share` the API returns.
pub struct ShareParts<'a> {
    pub id: &'a str,
    pub key: &'a str,
    pub page_id: &'a str,
    pub include_children: bool,
    pub search_indexing: bool,
    pub created_at: String,
    pub page_title: Option<&'a str>,
    pub page_slug_id: &'a str,
}

/// The `Share` the API returns. Fails, as `encodeURIComponent` does in
/// JavaScript, for a title whose slug was cut inside a surrogate pair.
pub fn share_json(share: &ShareParts) -> Result<Value> {
    let slug = try_encoded_title_slug(share.page_title).ok_or_else(|| AppError::other("URI malformed"))?;
    Ok(json!({
        "id": share.id,
        "key": share.key,
        "pageId": share.page_id,
        "includeChildren": share.include_children,
        "searchIndexing": share.search_indexing,
        "url": format!("{}/share/{}/p/{}-{}", config().app_url, share.key, slug, share.page_slug_id),
        "createdAt": share.created_at,
    }))
}

/// [`share_json`] for a row of [`select_share`].
pub fn to_share(row: &Row) -> Result<Value> {
    share_json(&ShareParts {
        id: &row.str("id"),
        key: &row.str("key"),
        page_id: &row.str("page_id"),
        include_children: row.bool("include_children"),
        search_indexing: row.bool("search_indexing"),
        created_at: row.iso("created_at"),
        page_title: row.opt_str("page_title").as_deref(),
        page_slug_id: &row.str("page_slug_id"),
    })
}

/// Condition: sharing is not disabled for the workspace or for the space aliased `space_alias`.
pub fn sharing_enabled(space_alias: &str) -> Expr {
    let workspace_disabled = scalar(
        Query::table("workspace")
            .key([1])
            .select("disabled", col("settings").json_text(["sharingDisabled"]).try_cast(Type::Bool)),
    );
    let space_disabled = col(&format!("{space_alias}.settings")).json_text(["sharingDisabled"]).try_cast(Type::Bool);
    coalesce([workspace_disabled, val(false)]).not().and(coalesce([space_disabled, val(false)]).not())
}

fn is_share_key(key: &str) -> bool {
    (1..=32).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

/// A live share by key: its page is not trashed and sharing is enabled for
/// the workspace and the page's space. The row also carries `space_id`.
pub async fn find_public_share(key: &str) -> Result<Option<Row>> {
    if !is_share_key(key) {
        return Ok(None);
    }
    Ok(db()
        .first(
            Query::table("shares")
                .alias("sh")
                .index("shares_key_key", KeyRange::eq([key]))
                .join(Query::table("pages").alias("sp").key([col("sh.page_id")]).filter(col("sp.deleted_at").is_null()))
                .join(Query::table("spaces").alias("s").key([col("sp.space_id")]).filter(sharing_enabled("s")))
                .select("id", col("sh.id"))
                .select("key", col("sh.key"))
                .select("page_id", col("sh.page_id"))
                .select("include_children", col("sh.include_children"))
                .select("search_indexing", col("sh.search_indexing"))
                .select("created_at", col("sh.created_at"))
                .select("page_title", col("sp.title"))
                .select("page_slug_id", col("sp.slug_id"))
                .select("space_id", col("sp.space_id")),
        )
        .await?)
}

/// Whether the share `key` exposes `page_id`: the page is the shared page, or a
/// non-trashed descendant of it when the share includes children.
pub async fn share_allows_page(key: &str, page_id: &str) -> Result<bool> {
    let Some(share) = find_public_share(key).await? else { return Ok(false) };
    let shared = share.str("page_id");
    if shared == page_id {
        return Ok(true);
    }
    if !share.bool("include_children") {
        return Ok(false);
    }
    let row = db()
        .first(
            Query::table("pages")
                .ancestors([[page_id]], "parent_id")
                .stop_at(col("id").eq(shared.as_str()).or(col("deleted_at").is_not_null()))
                .filter(col("id").eq(shared.as_str()).and(col("deleted_at").is_null()))
                .select("id", col("id"))
                .limit(1),
        )
        .await?;
    Ok(row.is_some())
}
