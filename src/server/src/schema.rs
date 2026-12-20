//! The tables, as the database is to hold them, and what brings a database up to them.
//!
//! The schema is declared here once, whole: [`tables`] is every table with
//! its columns, keys, indexes, checks and foreign keys. [`migrate`] runs on
//! every start, under a named lock so that two copies of the server starting
//! together take turns: a table that is not there is created, and a table
//! that is there gets the columns and indexes it lacks. Nothing is dropped
//! or changed. A check or a foreign key can only be declared when its table
//! is created (the database cannot add one to a table that exists), so a
//! new one on an existing table needs a table of its own, copied over.

use hoie_database_client::{col, list, ColumnDef, Db, Expr, IndexDef, OnDelete, TableDef, TextConfig, Type, Value};
use serde_json::json;

use crate::db::{client, DbError};
use crate::logger;

/// The name of the lock [`migrate`] holds.
const MIGRATE_LOCK: &str = "doc.migrate";

fn id() -> ColumnDef {
    ColumnDef::new("id", Type::Uuid).default_random_uuid()
}

fn uuid(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Uuid)
}

fn text(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Text)
}

fn flag(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Bool).default(false)
}

fn time(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Timestamp)
}

fn created_at() -> ColumnDef {
    time("created_at").default_now()
}

fn updated_at() -> ColumnDef {
    time("updated_at").default_now()
}

/// A JSON column that starts as `{}`.
fn object(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Json).default(Value::Json(hoie_database_client::Json::Object(Default::default())))
}

/// A list column that starts empty.
fn uuids(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::list(Type::Uuid)).default(Value::List(Vec::new()))
}

fn one_of(column: &str, values: &[&str]) -> Expr {
    col(column).in_list(list(values.iter().map(|v| Expr::from(*v))))
}

/// Exactly one of two columns is set.
fn exactly_one(a: &str, b: &str) -> Expr {
    col(a).is_null().ne(col(b).is_null())
}

/// Every table, each after the tables its foreign keys point at.
pub fn tables() -> Vec<TableDef> {
    let users = TableDef::new("users")
        .column(id())
        .column(text("email"))
        .column(text("name").default(""))
        .column(text("password_hash").nullable())
        .column(text("avatar").nullable())
        .column(text("role").default("member"))
        .column(text("locale").nullable())
        .column(text("timezone").nullable())
        .column(object("preferences"))
        .column(uuid("invited_by").nullable())
        .column(time("last_login_at").nullable())
        .column(time("deactivated_at").nullable())
        .column(created_at())
        .column(updated_at())
        // Single sign-on: the identity provider's subject the user is linked
        // to, and whether the provider manages their email.
        .column(text("auth_sub").nullable())
        .column(flag("email_from_provider"))
        .primary_key(["id"])
        .index(IndexDef::new("users_email_key").on_expr(col("email").lower()).unique())
        .index(IndexDef::new("users_auth_sub_key").on(["auth_sub"]).unique())
        .foreign_key(["invited_by"], "users", OnDelete::SetNull)
        .check("users_role_check", one_of("role", &["owner", "admin", "member"]));

    let sessions = TableDef::new("sessions")
        .column(id())
        .column(uuid("user_id"))
        .column(text("token_hash"))
        .column(text("user_agent").nullable())
        .column(text("ip").nullable())
        .column(created_at())
        .column(time("last_seen_at").default_now())
        .column(time("expires_at"))
        // On a session started through single sign-on: the provider's
        // session, and the refresh token used to re-check access.
        .column(text("auth_sid").nullable())
        .column(text("auth_refresh_token").nullable())
        .column(time("auth_recheck_at").nullable())
        // On a connector's grant (`mcp::grants`): its client, what the
        // authorization request asked, and the hashes of its live code or
        // tokens. A browser session has none of these.
        .column(uuid("client_id").nullable())
        .column(ColumnDef::new("connector", Type::Json).nullable())
        .column(text("code_hash").nullable())
        .column(text("access_hash").nullable())
        .column(time("access_expires_at").nullable())
        .column(text("refresh_hash").nullable())
        .column(text("previous_refresh_hash").nullable())
        .primary_key(["id"])
        .unique("sessions_token_hash_key", ["token_hash"])
        .index(IndexDef::new("sessions_user_idx").on(["user_id"]))
        .index(IndexDef::new("sessions_expires_idx").on(["expires_at"]))
        .index(IndexDef::new("sessions_auth_sid_idx").on(["auth_sid"]).filter(col("auth_sid").is_not_null()))
        .foreign_key(["user_id"], "users", OnDelete::Cascade);

    let user_tokens = TableDef::new("user_tokens")
        .column(id())
        .column(uuid("user_id"))
        .column(text("purpose"))
        .column(text("token_hash"))
        .column(time("expires_at"))
        .column(created_at())
        .primary_key(["id"])
        .unique("user_tokens_token_hash_key", ["token_hash"])
        .index(IndexDef::new("user_tokens_user_idx").on(["user_id", "purpose"]))
        .index(IndexDef::new("user_tokens_expires_idx").on(["expires_at"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade);

    // MCP connectors registered through dynamic client registration (`mcp::grants`).
    let oauth_clients = TableDef::new("oauth_clients")
        .column(id())
        .column(text("name"))
        .column(ColumnDef::new("redirect_uris", Type::list(Type::Text)))
        // Set for a confidential client, which authenticates at the token endpoint.
        .column(text("secret_hash").nullable())
        .column(created_at())
        // Pushed back each time the client gets tokens; a client unused past it is forgotten.
        .column(time("expires_at"))
        .primary_key(["id"])
        .index(IndexDef::new("oauth_clients_expires_idx").on(["expires_at"]));

    // A connector's consent waiting on the sign-in at the identity provider made for it (`mcp::oauth`).
    let oauth_consents = TableDef::new("oauth_consents")
        .column(id())
        .column(uuid("client_id"))
        .column(text("secret_hash"))
        .column(text("login_state"))
        .column(ColumnDef::new("request", Type::Json))
        .column(time("expires_at"))
        .primary_key(["id"])
        .index(IndexDef::new("oauth_consents_expires_idx").on(["expires_at"]))
        .foreign_key(["client_id"], "oauth_clients", OnDelete::Cascade);

    let groups = TableDef::new("groups")
        .column(id())
        .column(text("name"))
        .column(text("description").nullable())
        .column(flag("is_default"))
        .column(uuid("created_by").nullable())
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .index(IndexDef::new("groups_name_key").on_expr(col("name").lower()).unique())
        .foreign_key(["created_by"], "users", OnDelete::SetNull);

    let group_members = TableDef::new("group_members")
        .column(uuid("group_id"))
        .column(uuid("user_id"))
        .column(created_at())
        .primary_key(["group_id", "user_id"])
        .index(IndexDef::new("group_members_user_idx").on(["user_id"]))
        .foreign_key(["group_id"], "groups", OnDelete::Cascade)
        .foreign_key(["user_id"], "users", OnDelete::Cascade);

    let invitations = TableDef::new("invitations")
        .column(id())
        .column(text("email"))
        .column(text("role").default("member"))
        .column(uuids("group_ids"))
        .column(text("token_hash"))
        .column(uuid("invited_by").nullable())
        .column(created_at())
        .primary_key(["id"])
        .index(IndexDef::new("invitations_email_key").on_expr(col("email").lower()).unique())
        .index(IndexDef::new("invitations_token_hash_idx").on(["token_hash"]))
        .foreign_key(["invited_by"], "users", OnDelete::SetNull)
        .check("invitations_role_check", one_of("role", &["admin", "member"]));

    let spaces = TableDef::new("spaces")
        .column(id())
        .column(text("name"))
        .column(text("slug"))
        .column(text("description").nullable())
        .column(text("icon").nullable())
        .column(object("settings"))
        .column(uuid("created_by").nullable())
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .index(IndexDef::new("spaces_slug_key").on_expr(col("slug").lower()).unique())
        .foreign_key(["created_by"], "users", OnDelete::SetNull);

    // One row, id 1.
    let workspace = TableDef::new("workspace")
        .column(ColumnDef::new("id", Type::Int).default(1))
        .column(text("name").default("My workspace"))
        .column(text("description").nullable())
        .column(text("logo").nullable())
        .column(ColumnDef::new("email_domains", Type::list(Type::Text)).default(Value::List(Vec::new())))
        .column(object("settings"))
        .column(uuid("default_space_id").nullable())
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .foreign_key(["default_space_id"], "spaces", OnDelete::SetNull)
        .check("workspace_id_check", col("id").eq(1));

    let space_members = TableDef::new("space_members")
        .column(id())
        .column(uuid("space_id"))
        .column(uuid("user_id").nullable())
        .column(uuid("group_id").nullable())
        .column(text("role"))
        .column(uuid("added_by").nullable())
        .column(created_at())
        .primary_key(["id"])
        .index(IndexDef::new("space_members_user_key").on(["space_id", "user_id"]).unique().filter(col("user_id").is_not_null()))
        .index(IndexDef::new("space_members_group_key").on(["space_id", "group_id"]).unique().filter(col("group_id").is_not_null()))
        .index(IndexDef::new("space_members_space_idx").on(["space_id"]))
        .index(IndexDef::new("space_members_user_idx").on(["user_id"]))
        .index(IndexDef::new("space_members_group_idx").on(["group_id"]))
        .foreign_key(["space_id"], "spaces", OnDelete::Cascade)
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .foreign_key(["group_id"], "groups", OnDelete::Cascade)
        .foreign_key(["added_by"], "users", OnDelete::SetNull)
        .check("space_members_role_check", one_of("role", &["admin", "writer", "reader"]))
        .check("space_members_member_check", exactly_one("user_id", "group_id"));

    let pages = TableDef::new("pages")
        .column(id())
        .column(text("slug_id"))
        .column(uuid("space_id"))
        .column(uuid("parent_id").nullable())
        .column(text("position"))
        .column(text("title").nullable())
        .column(text("icon").nullable())
        .column(text("cover").nullable())
        .column(ColumnDef::new("content", Type::Json).nullable())
        .column(text("text_content").nullable())
        // Version of the live document: the number of collaborative steps applied.
        .column(ColumnDef::new("doc_version", Type::Int).default(0))
        .column(uuid("creator_id").nullable())
        .column(uuid("last_editor_id").nullable())
        .column(uuids("contributor_ids"))
        .column(created_at())
        .column(updated_at())
        .column(time("deleted_at").nullable())
        .column(uuid("deleted_by").nullable())
        // A base holds a typed table of rows instead of a document.
        .column(flag("is_base"))
        .primary_key(["id"])
        .unique("pages_slug_id_key", ["slug_id"])
        .index(IndexDef::new("pages_tree_idx").on(["space_id", "parent_id", "position", "id"]))
        // Children in order, and the index `descendants` walks a tree by.
        .index(IndexDef::new("pages_parent_idx").on(["parent_id", "position", "id"]))
        .index(IndexDef::new("pages_updated_idx").on_desc("updated_at").on(["id"]).filter(col("deleted_at").is_null()))
        .index(IndexDef::new("pages_deleted_idx").on(["space_id", "deleted_at"]).filter(col("deleted_at").is_not_null()))
        .index(IndexDef::new("pages_deleted_at_idx").on(["deleted_at"]).filter(col("deleted_at").is_not_null()))
        // Titles weigh more than text, as Postgres' weights A and B did.
        .index(IndexDef::new("pages_search").full_text(
            TextConfig::Simple,
            [(col("title"), 1.0), (col("text_content").left(1_000_000), 0.4)],
        ))
        .index(IndexDef::new("pages_title_search").full_text(TextConfig::Simple, [(col("title"), 1.0)]))
        .foreign_key(["space_id"], "spaces", OnDelete::Cascade)
        .foreign_key(["parent_id"], "pages", OnDelete::Cascade)
        .foreign_key(["creator_id"], "users", OnDelete::SetNull)
        .foreign_key(["last_editor_id"], "users", OnDelete::SetNull)
        .foreign_key(["deleted_by"], "users", OnDelete::SetNull);

    let page_versions = TableDef::new("page_versions")
        .column(id())
        .column(uuid("page_id"))
        .column(text("title").nullable())
        .column(text("icon").nullable())
        .column(ColumnDef::new("content", Type::Json).nullable())
        .column(uuid("editor_id").nullable())
        .column(uuids("contributor_ids"))
        .column(created_at())
        .primary_key(["id"])
        .index(IndexDef::new("page_versions_page_idx").on(["page_id"]).on_desc("created_at").on(["id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["editor_id"], "users", OnDelete::SetNull);

    let comments = TableDef::new("comments")
        .column(id())
        .column(uuid("page_id"))
        .column(uuid("parent_id").nullable())
        .column(uuid("author_id").nullable())
        .column(ColumnDef::new("body", Type::Json))
        .column(text("quote").nullable())
        .column(flag("anchored"))
        .column(created_at())
        .column(updated_at())
        .column(time("edited_at").nullable())
        .column(time("resolved_at").nullable())
        .column(uuid("resolved_by").nullable())
        .primary_key(["id"])
        .index(IndexDef::new("comments_page_idx").on(["page_id", "created_at", "id"]))
        .index(IndexDef::new("comments_parent_idx").on(["parent_id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["parent_id"], "comments", OnDelete::Cascade)
        .foreign_key(["author_id"], "users", OnDelete::SetNull)
        .foreign_key(["resolved_by"], "users", OnDelete::SetNull);

    let files = TableDef::new("files")
        .column(id())
        .column(text("purpose").default("page"))
        .column(uuid("page_id").nullable())
        .column(uuid("space_id").nullable())
        .column(uuid("uploader_id").nullable())
        .column(text("name"))
        .column(text("mime").default("application/octet-stream"))
        .column(ColumnDef::new("size", Type::Int).default(0))
        .column(text("storage_key"))
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .index(IndexDef::new("files_page_idx").on(["page_id"]))
        .index(IndexDef::new("files_space_idx").on(["space_id"]))
        .index(IndexDef::new("files_storage_key_idx").on(["storage_key"]))
        .foreign_key(["page_id"], "pages", OnDelete::SetNull)
        .foreign_key(["space_id"], "spaces", OnDelete::SetNull)
        .foreign_key(["uploader_id"], "users", OnDelete::SetNull)
        .check("files_purpose_check", one_of("purpose", &["page", "avatar", "workspace-logo", "space-icon"]));

    let shares = TableDef::new("shares")
        .column(id())
        .column(text("key"))
        .column(uuid("page_id"))
        .column(flag("include_children"))
        .column(flag("search_indexing"))
        .column(uuid("created_by").nullable())
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .unique("shares_key_key", ["key"])
        .unique("shares_page_id_key", ["page_id"])
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["created_by"], "users", OnDelete::SetNull);

    let favorites = TableDef::new("favorites")
        .column(id())
        .column(uuid("user_id"))
        .column(uuid("page_id").nullable())
        .column(uuid("space_id").nullable())
        .column(created_at())
        .primary_key(["id"])
        .index(IndexDef::new("favorites_page_key").on(["user_id", "page_id"]).unique().filter(col("page_id").is_not_null()))
        .index(IndexDef::new("favorites_space_key").on(["user_id", "space_id"]).unique().filter(col("space_id").is_not_null()))
        .index(IndexDef::new("favorites_user_idx").on(["user_id", "created_at", "id"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["space_id"], "spaces", OnDelete::Cascade)
        .check("favorites_target_check", exactly_one("page_id", "space_id"));

    let watchers = TableDef::new("watchers")
        .column(id())
        .column(uuid("user_id"))
        .column(uuid("page_id").nullable())
        .column(uuid("space_id").nullable())
        .column(created_at())
        .primary_key(["id"])
        .index(IndexDef::new("watchers_page_key").on(["user_id", "page_id"]).unique().filter(col("page_id").is_not_null()))
        .index(IndexDef::new("watchers_space_key").on(["user_id", "space_id"]).unique().filter(col("space_id").is_not_null()))
        .index(IndexDef::new("watchers_page_idx").on(["page_id"]))
        .index(IndexDef::new("watchers_space_idx").on(["space_id"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["space_id"], "spaces", OnDelete::Cascade)
        .check("watchers_target_check", exactly_one("page_id", "space_id"));

    let labels = TableDef::new("labels")
        .column(id())
        .column(text("name"))
        .column(created_at())
        .primary_key(["id"])
        .unique("labels_name_key", ["name"]);

    let page_labels = TableDef::new("page_labels")
        .column(uuid("page_id"))
        .column(uuid("label_id"))
        .column(created_at())
        .primary_key(["page_id", "label_id"])
        .index(IndexDef::new("page_labels_label_idx").on(["label_id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["label_id"], "labels", OnDelete::Cascade);

    let page_links = TableDef::new("page_links")
        .column(uuid("source_id"))
        .column(uuid("target_id"))
        .primary_key(["source_id", "target_id"])
        .index(IndexDef::new("page_links_target_idx").on(["target_id"]))
        .foreign_key(["source_id"], "pages", OnDelete::Cascade)
        .foreign_key(["target_id"], "pages", OnDelete::Cascade);

    let synced_blocks = TableDef::new("synced_blocks")
        .column(uuid("page_id"))
        .column(text("block_id"))
        .column(ColumnDef::new("content", Type::Json))
        .column(updated_at())
        .primary_key(["page_id", "block_id"])
        .index(IndexDef::new("synced_blocks_block_idx").on(["block_id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade);

    let notifications = TableDef::new("notifications")
        .column(id())
        .column(uuid("user_id"))
        .column(text("kind"))
        .column(uuid("actor_id").nullable())
        .column(uuid("page_id").nullable())
        .column(uuid("comment_id").nullable())
        .column(object("data"))
        .column(created_at())
        .column(time("read_at").nullable())
        .column(time("emailed_at").nullable())
        .primary_key(["id"])
        .index(IndexDef::new("notifications_user_idx").on(["user_id"]).on_desc("created_at").on(["id"]))
        .index(IndexDef::new("notifications_unsent_idx").on(["created_at"]).filter(col("emailed_at").is_null()))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .foreign_key(["actor_id"], "users", OnDelete::SetNull)
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["comment_id"], "comments", OnDelete::Cascade);

    let base_properties = TableDef::new("base_properties")
        .column(uuid("page_id"))
        // Short opaque id; row cells are keyed by it.
        .column(text("id"))
        .column(text("name"))
        .column(text("type"))
        .column(object("options"))
        .column(flag("is_primary"))
        .column(text("position"))
        .column(created_at())
        .column(updated_at())
        .primary_key(["page_id", "id"])
        // Formulas refer to properties by name, so names are unique per base.
        .index(IndexDef::new("base_properties_name_key").on(["page_id"]).on_expr(col("name").trim().lower()).unique())
        .index(IndexDef::new("base_properties_order_idx").on(["page_id", "position", "id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade);

    let base_rows = TableDef::new("base_rows")
        .column(id())
        .column(uuid("page_id"))
        .column(object("cells"))
        .column(text("position"))
        .column(uuid("creator_id").nullable())
        .column(uuid("last_editor_id").nullable())
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .index(IndexDef::new("base_rows_order_idx").on(["page_id", "position", "id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["creator_id"], "users", OnDelete::SetNull)
        .foreign_key(["last_editor_id"], "users", OnDelete::SetNull);

    let base_views = TableDef::new("base_views")
        .column(id())
        .column(uuid("page_id"))
        .column(text("name"))
        .column(text("type"))
        .column(object("config"))
        .column(text("position"))
        .column(uuid("creator_id").nullable())
        .column(created_at())
        .column(updated_at())
        .primary_key(["id"])
        .index(IndexDef::new("base_views_page_idx").on(["page_id", "position", "id"]))
        .foreign_key(["page_id"], "pages", OnDelete::Cascade)
        .foreign_key(["creator_id"], "users", OnDelete::SetNull)
        .check("base_views_type_check", one_of("type", &["table", "kanban", "calendar"]));

    // The lease of the one server copy that runs realtime (see realtime/leader.rs). One row, id 1.
    let realtime_leader = TableDef::new("realtime_leader")
        .column(ColumnDef::new("id", Type::Int).default(1))
        .column(text("holder"))
        .column(time("expires_at"))
        .primary_key(["id"])
        .check("realtime_leader_id_check", col("id").eq(1));

    vec![
        users,
        sessions,
        user_tokens,
        oauth_clients,
        oauth_consents,
        groups,
        group_members,
        invitations,
        spaces,
        workspace,
        space_members,
        pages,
        page_versions,
        comments,
        files,
        shares,
        favorites,
        watchers,
        labels,
        page_labels,
        page_links,
        synced_blocks,
        notifications,
        base_properties,
        base_rows,
        base_views,
        realtime_leader,
    ]
}

/// Brings the database up to [`tables`]: creates the tables that are not
/// there, and adds the columns and indexes that existing tables lack. Each
/// change is logged. Two copies starting together take turns.
pub async fn migrate() -> Result<(), DbError> {
    let db = client();
    let lock = db.lock(MIGRATE_LOCK).await?;
    let result = apply(db).await;
    // The lock goes with its connection if unlocking fails.
    let _ = lock.unlock().await;
    result
}

async fn apply(db: &hoie_database_client::Client) -> Result<(), DbError> {
    let existing = db.describe().await?;
    for table in tables() {
        let Some(held) = existing.iter().find(|t| t.name == table.name) else {
            let name = table.name.clone();
            db.create_table(table).await?;
            logger::info_with("table created", json!({ "table": name }));
            continue;
        };
        for column in &table.columns {
            if !held.columns.iter().any(|c| c.name == column.name) {
                db.add_column(&table.name, column.clone()).await?;
                logger::info_with("column added", json!({ "table": table.name, "column": column.name }));
            }
        }
        for index in &table.indexes {
            if held.find_index(&index.name).is_none() {
                db.create_index(&table.name, index.clone()).await?;
                logger::info_with("index created", json!({ "table": table.name, "index": index.name }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_foreign_key_points_at_a_table_declared_before_it_or_itself() {
        let tables = tables();
        for (i, table) in tables.iter().enumerate() {
            for fk in &table.foreign_keys {
                let target = tables.iter().position(|t| t.name == fk.ref_table).unwrap_or_else(|| panic!("{} points at {}", table.name, fk.ref_table));
                assert!(target <= i, "{} points at {}, declared after it", table.name, fk.ref_table);
            }
        }
    }

    #[test]
    fn names_are_unique() {
        let tables = tables();
        let mut names: Vec<&str> = tables.iter().map(|t| t.name.as_str()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), tables.len());
        let mut indexes: Vec<&str> = tables.iter().flat_map(|t| t.indexes.iter().map(|i| i.name.as_str())).collect();
        let count = indexes.len();
        indexes.sort();
        indexes.dedup();
        assert_eq!(indexes.len(), count);
    }
}
