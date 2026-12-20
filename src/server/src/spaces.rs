//! Spaces and the workspace, and first-run setup.

use hoie_database_client::{call, col, concat, count, excluded, now, null, scalar, val, when, Expr, Func, Insert, KeyRange, Query, Update, PRIMARY};
use serde_json::{json, Map, Value};

use crate::common::ids::is_uuid;
use crate::db::{self, db, Conn, Row};
use crate::http::Result;
use crate::logger::now_iso;
use crate::permissions::{rank_to_role, role_rank};
use crate::users::image_url;

/// Spaces aliased `s` with the user's role rank and member count.
pub fn space_query(user_id: &str) -> Query {
    let member_count = scalar(
        Query::table("space_members")
            .alias("sm")
            .index("space_members_space_idx", KeyRange::eq([col("s.id")]))
            .select("n", count()),
    );
    Query::table("spaces")
        .alias("s")
        .whole()
        .columns(["s.id", "s.name", "s.slug", "s.description", "s.icon", "s.settings", "s.created_at"])
        .select("rank", role_rank("s.id", user_id))
        .select("member_count", member_count)
}

/// A space as the API returns it.
pub fn to_space(row: &Row) -> Value {
    let settings = row.opt_json("settings").filter(|s| !s.is_null()).unwrap_or_else(|| json!({}));
    json!({
        "id": row.str("id"),
        "name": row.str("name"),
        "slug": row.str("slug"),
        "description": row.opt_str("description"),
        "iconUrl": image_url(row.opt_str("icon").as_deref()),
        "settings": settings,
        "role": rank_to_role(row.opt_i64("rank")),
        "memberCount": row.i64("member_count"),
        "createdAt": row.iso("created_at"),
    })
}

/// Expression building a `SpaceRef` JSON object from a spaces row alias.
pub fn space_ref_json(alias: &str) -> Expr {
    let field = |name: &str| col(&format!("{alias}.{name}"));
    let icon = field("icon");
    call(
        Func::JsonObject,
        [
            val("id"),
            field("id"),
            val("name"),
            field("name"),
            val("slug"),
            field("slug"),
            val("iconUrl"),
            when(icon.clone().is_null(), null(), concat([val("/api/images/"), icon])),
        ],
    )
}

/// Finds a space by id or slug, with the user's role.
pub async fn find_space(user_id: &str, reference: &str) -> Result<Option<Row>> {
    let key = reference.to_lowercase();
    let query = if is_uuid(&key) {
        space_query(user_id).key([key])
    } else {
        space_query(user_id).index("spaces_slug_key", KeyRange::eq([db::text(&key)]))
    };
    Ok(db().first(query).await?)
}

/// The workspace as the API returns it.
pub async fn get_workspace() -> Result<Value> {
    let row = db().first(Query::table("workspace").key([1])).await?;
    let mut workspace = Map::new();
    match row {
        Some(row) => {
            workspace.insert("name".into(), Value::String(row.str("name")));
            workspace.insert("description".into(), row.value("description"));
            workspace.insert("logoUrl".into(), image_url(row.opt_str("logo").as_deref()));
            workspace.insert("emailDomains".into(), json!(row.strings("email_domains")));
            workspace.insert("settings".into(), row.opt_json("settings").filter(|s| !s.is_null()).unwrap_or_else(|| json!({})));
            workspace.insert("defaultSpaceId".into(), row.value("default_space_id"));
            workspace.insert("createdAt".into(), Value::String(row.opt_iso("created_at").unwrap_or_else(now_iso)));
        }
        None => {
            workspace.insert("name".into(), json!(""));
            workspace.insert("description".into(), Value::Null);
            workspace.insert("logoUrl".into(), Value::Null);
            workspace.insert("emailDomains".into(), json!([]));
            workspace.insert("settings".into(), json!({}));
            workspace.insert("defaultSpaceId".into(), Value::Null);
            workspace.insert("createdAt".into(), Value::String(now_iso()));
        }
    }
    Ok(Value::Object(workspace))
}

/// The workspace's allowed email domains.
pub fn email_domains(workspace: &Value) -> Vec<String> {
    workspace["emailDomains"].as_array().map(|d| d.iter().filter_map(|v| v.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Serializes first-run setup until the transaction ends, so a workspace is set up once even when two first sign-ins race.
/// Transactions in hoie-database are already exclusive, so this is a no-op.
pub async fn lock_setup(_tx: Conn<'_>) -> Result<()> {
    Ok(())
}

/// First-run setup for the workspace's first user, inside the transaction that
/// created them: names the workspace, creates the default group `Everyone` and
/// a `General` space with that user as its admin.
pub async fn init_workspace(tx: Conn<'_>, workspace_name: &str, user_id: &str) -> Result<()> {
    tx.insert(
        Insert::into("workspace")
            .set("id", 1)
            .set("name", db::text(workspace_name))
            .on_conflict_update(PRIMARY)
            .update("name", excluded("name"))
            .update("updated_at", now()),
    )
    .await?;
    let group = tx
        .insert(
            Insert::into("groups")
                .set("name", "Everyone")
                .set("description", "Every member of the workspace")
                .set("is_default", true)
                .set("created_by", user_id)
                .returning(["id"]),
        )
        .await?
        .first()
        .map(|r| r.str("id"))
        .unwrap_or_default();
    tx.insert(Insert::into("group_members").set("group_id", group.as_str()).set("user_id", user_id)).await?;
    let space = tx
        .insert(Insert::into("spaces").set("name", "General").set("slug", "general").set("created_by", user_id).returning(["id"]))
        .await?
        .first()
        .map(|r| r.str("id"))
        .unwrap_or_default();
    tx.insert(
        Insert::into("space_members")
            .set("space_id", space.as_str())
            .set("user_id", user_id)
            .set("role", "admin")
            .set("added_by", user_id),
    )
    .await?;
    tx.update(Update::table("workspace").key([1]).set("default_space_id", space.as_str())).await?;
    Ok(())
}
