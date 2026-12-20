//! `/groups/*`.

use hoie_database_client::{col, count, now, scalar, val, Delete, Insert, KeyRange, Query, Update};
use serde_json::{json, Value};

use crate::common::ids::is_uuid;
use crate::db::{self, db, Row};
use crate::handler;
use crate::http::{bad_request, conflict, empty, forbidden_with, get, http_error, not_found, post, read_json, Ctx, Reply, Result, Route};
use crate::permissions::require_workspace_admin;
use crate::realtime::hub::membership_changed;
use crate::users::{to_user, UserRow};
use crate::validate::{input, max, Input};

fn group_query() -> Query {
    let member_count = scalar(
        Query::table("group_members")
            .alias("gm")
            .range(KeyRange::eq([col("g.id")]))
            .select("n", count()),
    );
    Query::table("groups")
        .alias("g")
        .whole()
        .columns(["g.id", "g.name", "g.description", "g.is_default"])
        .select("member_count", member_count)
}

/// A group as the API returns it.
pub fn to_group(row: &Row) -> Value {
    json!({
        "id": row.str("id"),
        "name": row.str("name"),
        "description": row.opt_str("description"),
        "isDefault": row.bool("is_default"),
        "memberCount": row.i64("member_count"),
    })
}

/// [`to_group`] for a group a query built with `JsonObject` (snake-case keys).
pub fn to_group_json(group: &Value) -> Value {
    json!({
        "id": group["id"],
        "name": group["name"],
        "description": group["description"],
        "isDefault": group["is_default"],
        "memberCount": group["member_count"].as_i64().unwrap_or(0),
    })
}

async fn find_group(id: &str) -> Result<Row> {
    if !is_uuid(id) {
        return Err(not_found("Group"));
    }
    db().first(group_query().key([id])).await?.ok_or_else(|| not_found("Group"))
}

async fn group_member_ids(group_id: &str) -> Result<Vec<String>> {
    Ok(db()
        .query(Query::table("group_members").range(KeyRange::eq([group_id])).select("user_id", col("user_id")))
        .await?
        .iter()
        .map(|r| r.str("user_id"))
        .collect())
}

async fn list(_ctx: &mut Ctx) -> Result<Reply> {
    let rows = db().query(group_query().order_by(col("g.is_default").desc()).order_by(col("g.name").lower())).await?;
    Ok(Value::Array(rows.iter().map(to_group).collect()).into())
}

async fn create(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let body = input(read_json(ctx).await?);
    let name = body.string("name", max(100))?;
    let description = body.nullable_string("description", max(500))?.into_option();
    let inserted = db()
        .insert(
            Insert::into("groups")
                .set("name", db::text(&name))
                .set("description", db::opt_text(description.as_deref()))
                .set("created_by", ctx.user().id.as_str())
                .returning(["id"]),
        )
        .await;
    match inserted {
        Ok(written) => {
            let id = written.first().map(|r| r.str("id")).unwrap_or_default();
            Ok(json!({ "group": to_group(&find_group(&id).await?) }).into())
        }
        Err(error) if error.is_unique_violation() => Err(conflict("name_taken", "A group with this name already exists")),
        Err(error) => Err(error.into()),
    }
}

async fn update(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let group = find_group(ctx.param("id")).await?;
    let body = input(read_json(ctx).await?);
    let name = body.optional_string("name", max(100))?;
    let description = body.nullable_string("description", max(500))?;
    if group.bool("is_default") && name.as_ref().is_some_and(|n| *n != group.str("name")) {
        return Err(forbidden_with("The default group cannot be renamed"));
    }
    let group_id = group.str("id");
    let mut stmt = Update::table("groups").key([group_id.as_str()]).set("updated_at", now());
    if let Some(ref name) = name {
        stmt = stmt.set("name", db::text(name));
    }
    if description.is_given() {
        stmt = stmt.set("description", db::opt_text(description.into_option().as_deref()));
    }
    let updated = db().update(stmt).await;
    match updated {
        Ok(_) => Ok(json!({ "group": to_group(&find_group(&group_id).await?) }).into()),
        Err(error) if error.is_unique_violation() => Err(conflict("name_taken", "A group with this name already exists")),
        Err(error) => Err(error.into()),
    }
}

async fn delete(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let group = find_group(ctx.param("id")).await?;
    if group.bool("is_default") {
        return Err(forbidden_with("The default group cannot be deleted"));
    }
    let group_id = group.str("id");
    let members = group_member_ids(&group_id).await?;
    db().delete(Delete::from("groups").key([group_id.as_str()])).await?;
    membership_changed(members);
    empty()
}

async fn members(ctx: &mut Ctx) -> Result<Reply> {
    let group = find_group(ctx.param("id")).await?;
    let query = Input::query(ctx);
    let limit = query.integer("limit", 1, 500)?.unwrap_or(50);
    let offset = query.integer("offset", 0, 1_000_000)?.unwrap_or(0);
    let rows = db()
        .query(
            Query::table("group_members")
                .alias("gm")
                .range(KeyRange::eq([group.str("id")]))
                .join(Query::table("users").alias("u").key([col("gm.user_id")]))
                .columns([
                    "u.id",
                    "u.email",
                    "u.name",
                    "u.avatar",
                    "u.role",
                    "u.locale",
                    "u.timezone",
                    "u.preferences",
                    "u.created_at",
                    "u.last_login_at",
                    "u.deactivated_at",
                    "u.auth_sub",
                    "u.email_from_provider",
                ])
                .order_by(col("u.name").lower())
                .order_by(col("u.id"))
                .offset(offset as u64)
                .limit(limit as u64),
        )
        .await?;
    let viewer = &ctx.user().id;
    let items: Vec<Value> = rows.iter().map(|row| Value::Object(to_user(&UserRow::from_row(row), Some(viewer)))).collect();
    Ok(json!({ "items": items, "total": group.i64("member_count") }).into())
}

async fn add_members(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let group = find_group(ctx.param("id")).await?;
    let user_ids = input(read_json(ctx).await?).uuids("userIds", 100)?.filter(|ids| !ids.is_empty());
    let Some(user_ids) = user_ids else { return Err(bad_request("userIds is required")) };
    let group_id = group.str("id");
    let source = Query::table("users")
        .keys(user_ids.iter().map(|id| [id.as_str()]))
        .select("group_id", val(group_id.as_str()))
        .select("user_id", col("id"));
    db().insert(Insert::into("group_members").columns(["group_id", "user_id"]).from_query(source).on_conflict_do_nothing()).await?;
    membership_changed(user_ids);
    empty()
}

async fn remove_member(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let group = find_group(ctx.param("id")).await?;
    let user_id = input(read_json(ctx).await?).uuid("userId")?;
    if group.bool("is_default") {
        return Err(http_error(403, "forbidden", "Members cannot be removed from the default group"));
    }
    db().delete(Delete::from("group_members").key([group.str("id"), user_id.clone()])).await?;
    membership_changed(vec![user_id]);
    empty()
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/groups", handler!(list)),
        post("/groups", handler!(create)),
        post("/groups/:id/update", handler!(update)),
        post("/groups/:id/delete", handler!(delete)),
        get("/groups/:id/members", handler!(members)),
        post("/groups/:id/members/add", handler!(add_members)),
        post("/groups/:id/members/remove", handler!(remove_member)),
    ]
}
