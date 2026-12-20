//! `/spaces/*`: spaces, their members and icons.

use std::sync::OnceLock;

use hoie_database_client::{call, coalesce, col, count, excluded, now, null, scalar, val, when, Delete, Func, Insert, KeyRange, Query, Update};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::common::ids::is_uuid;
use crate::db::{self, begin, db, Row};
use crate::files::{remove_image, save_image};
use crate::handler;
use crate::http::{bad_request, conflict, empty, forbidden_with, form_file, get, http_error, not_found, post, read_form, read_json, Ctx, Reply, Result, Route};
use crate::permissions::{is_workspace_admin, readable_space_ids, require_space_manager, require_workspace_admin};
use crate::realtime::hub::membership_changed;
use crate::routes::groups::to_group_json;
use crate::spaces::{find_space, space_query, to_space};
use crate::storage;
use crate::users::{to_user, UserRow};
use crate::validate::{input, max, min_max, StringRule};

const ROLES: &[&str] = &["admin", "writer", "reader"];
const SLUG_RULE: StringRule = min_max(2, 50);

fn parse_slug(value: &str) -> Result<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^[a-z0-9-]{2,50}$").expect("slug pattern"));
    let slug = value.to_lowercase();
    if !re.is_match(&slug) {
        return Err(bad_request("slug must be 2–50 characters of a-z, 0-9 and -"));
    }
    Ok(slug)
}

async fn space_by_id(user_id: &str, id: &str) -> Result<Row> {
    if !is_uuid(id) {
        return Err(not_found("Space"));
    }
    find_space(user_id, id).await?.ok_or_else(|| not_found("Space"))
}

/// User ids affected by a space membership row (the user, or every member of the group).
async fn affected_users(space_member_ids: &[String]) -> Result<Vec<String>> {
    if space_member_ids.is_empty() {
        return Ok(Vec::new());
    }
    let direct = db()
        .query(
            Query::table("space_members")
                .alias("sm")
                .keys(space_member_ids.iter().map(|id| [id.as_str()]))
                .filter(col("sm.user_id").is_not_null())
                .select("user_id", col("sm.user_id")),
        )
        .await?;
    let via_group = db()
        .query(
            Query::table("space_members")
                .alias("sm")
                .keys(space_member_ids.iter().map(|id| [id.as_str()]))
                .filter(col("sm.group_id").is_not_null())
                .join(Query::table("group_members").alias("gm").range(KeyRange::eq([col("sm.group_id")])))
                .select("user_id", col("gm.user_id")),
        )
        .await?;
    let mut users: Vec<String> = Vec::new();
    for r in direct.iter().chain(via_group.iter()) {
        let id = r.str("user_id");
        if !users.contains(&id) {
            users.push(id);
        }
    }
    Ok(users)
}

async fn space_reply(user_id: &str, space_id: &str) -> Result<Reply> {
    Ok(json!({ "space": to_space(&space_by_id(user_id, space_id).await?) }).into())
}

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let user_id = &ctx.user().id;
    let rows = db()
        .query(
            space_query(user_id)
                .filter(col("s.id").in_list(readable_space_ids(user_id)))
                .order_by(col("s.name").lower())
                .order_by(col("s.id")),
        )
        .await?;
    Ok(Value::Array(rows.iter().map(to_space).collect()).into())
}

async fn list_all(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let rows = db().query(space_query(&ctx.user().id).order_by(col("s.name").lower()).order_by(col("s.id"))).await?;
    Ok(Value::Array(rows.iter().map(to_space).collect()).into())
}

async fn create(ctx: &mut Ctx) -> Result<Reply> {
    let body = input(read_json(ctx).await?);
    let name = body.string("name", max(100))?;
    let slug = parse_slug(&body.string("slug", SLUG_RULE)?)?;
    let description = body.nullable_string("description", max(500))?.into_option();
    let user_id = ctx.user().id.clone();
    let created = begin(async |tx| -> Result<String> {
        let space = tx
            .insert(
                Insert::into("spaces")
                    .set("name", db::text(&name))
                    .set("slug", db::text(&slug))
                    .set("description", db::opt_text(description.as_deref()))
                    .set("created_by", user_id.as_str())
                    .returning(["id"]),
            )
            .await?
            .first();
        let id = space.map(|s| s.str("id")).unwrap_or_default();
        tx.insert(
            Insert::into("space_members")
                .set("space_id", id.as_str())
                .set("user_id", user_id.as_str())
                .set("role", "admin")
                .set("added_by", user_id.as_str()),
        )
        .await?;
        Ok(id)
    })
    .await;
    match created {
        Ok(id) => {
            membership_changed(vec![user_id.clone()]);
            space_reply(&user_id, &id).await
        }
        Err(error) if error.is_unique_violation() => Err(conflict("slug_taken", "That slug is already in use")),
        Err(error) => Err(error),
    }
}

async fn show(ctx: &mut Ctx) -> Result<Reply> {
    let space = find_space(&ctx.user().id, ctx.param("space")).await?;
    match space {
        Some(space) if !space.is_null("rank") || is_workspace_admin(ctx.user()) => Ok(json!({ "space": to_space(&space) }).into()),
        _ => Err(not_found("Space")),
    }
}

async fn update(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space = space_by_id(&user.id, ctx.param("id")).await?;
    let space_id = space.str("id");
    require_space_manager(&user, &space_id).await?;
    let body = input(read_json(ctx).await?);
    let name = body.optional_string("name", max(100))?;
    let slug = body.optional_string("slug", SLUG_RULE)?.map(|s| parse_slug(&s)).transpose()?;
    let description = body.nullable_string("description", max(500))?;
    let mut settings = Map::new();
    if let Some(value) = body.object("settings")?.and_then(|s| s.get("sharingDisabled")) {
        if !value.is_boolean() {
            return Err(bad_request("settings.sharingDisabled must be a boolean"));
        }
        settings.insert("sharingDisabled".into(), value.clone());
    }
    let sharing_disabled = settings.get("sharingDisabled") == Some(&Value::Bool(true));
    let updated = begin(async |tx| -> Result<()> {
        let mut stmt = Update::table("spaces").key([space_id.as_str()]).set("updated_at", now());
        if let Some(ref name) = name {
            stmt = stmt.set("name", db::text(name));
        }
        if let Some(ref slug) = slug {
            stmt = stmt.set("slug", db::text(slug));
        }
        if description.is_given() {
            stmt = stmt.set("description", db::opt_text(description.clone().into_option().as_deref()));
        }
        if !settings.is_empty() {
            stmt = stmt.set("settings", col("settings").json_merge(db::json(&Value::Object(settings.clone()))));
        }
        tx.update(stmt).await?;
        if sharing_disabled {
            let page_ids: Vec<String> = tx
                .query(Query::table("pages").index("pages_tree_idx", KeyRange::eq([space_id.as_str()])).select("id", col("id")))
                .await?
                .iter()
                .map(|r| r.str("id"))
                .collect();
            if !page_ids.is_empty() {
                tx.delete(Delete::from("shares").index_ranges("shares_page_id_key", page_ids.iter().map(|id| KeyRange::eq([id.as_str()]))))
                    .await?;
            }
        }
        Ok(())
    })
    .await;
    match updated {
        Ok(()) => space_reply(&user.id, &space_id).await,
        Err(error) if error.is_unique_violation() => Err(conflict("slug_taken", "That slug is already in use")),
        Err(error) => Err(error),
    }
}

async fn delete(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space_id = space_by_id(&user.id, ctx.param("id")).await?.str("id");
    require_space_manager(&user, &space_id).await?;
    let members: Vec<String> = db()
        .query(Query::table("space_members").index("space_members_space_idx", KeyRange::eq([space_id.as_str()])).select("id", col("id")))
        .await?
        .iter()
        .map(|m| m.str("id"))
        .collect();
    let affected = affected_users(&members).await?;
    let storage_keys = begin(async |tx| -> Result<Vec<String>> {
        let page_ids: Vec<String> = tx
            .query(Query::table("pages").index("pages_tree_idx", KeyRange::eq([space_id.as_str()])).select("id", col("id")))
            .await?
            .iter()
            .map(|r| r.str("id"))
            .collect();
        let mut keys: Vec<String> = tx
            .delete(Delete::from("files").index("files_space_idx", KeyRange::eq([space_id.as_str()])).returning(["storage_key"]))
            .await?
            .rows
            .iter()
            .map(|r| r.str("storage_key"))
            .collect();
        if !page_ids.is_empty() {
            let page_files = tx
                .delete(
                    Delete::from("files")
                        .index_ranges("files_page_idx", page_ids.iter().map(|id| KeyRange::eq([id.as_str()])))
                        .returning(["storage_key"]),
                )
                .await?;
            keys.extend(page_files.rows.iter().map(|r| r.str("storage_key")));
        }
        tx.delete(Delete::from("spaces").key([space_id.as_str()])).await?;
        Ok(keys)
    })
    .await?;
    storage::remove_many(&storage_keys).await?;
    membership_changed(affected);
    empty()
}

async fn icon(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space = space_by_id(&user.id, ctx.param("id")).await?;
    let space_id = space.str("id");
    require_space_manager(&user, &space_id).await?;
    let form = read_form(ctx, 11 * 1024 * 1024).await?;
    let name = save_image(&form_file(&form, "file")?, "space-icon", &user.id, Some(&space_id)).await?;
    db().update(Update::table("spaces").key([space_id.as_str()]).set("icon", db::text(&name)).set("updated_at", now())).await?;
    remove_image(space.opt_str("icon").as_deref()).await?;
    space_reply(&user.id, &space_id).await
}

async fn remove_icon(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space = space_by_id(&user.id, ctx.param("id")).await?;
    let space_id = space.str("id");
    require_space_manager(&user, &space_id).await?;
    db().update(Update::table("spaces").key([space_id.as_str()]).set("icon", null()).set("updated_at", now())).await?;
    remove_image(space.opt_str("icon").as_deref()).await?;
    space_reply(&user.id, &space_id).await
}

async fn members(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space = space_by_id(&user.id, ctx.param("id")).await?;
    if space.is_null("rank") && !is_workspace_admin(&user) {
        return Err(not_found("Space"));
    }
    let user_json = when(
        col("u.id").is_null(),
        null(),
        call(
            Func::JsonObject,
            [
                val("id"),
                col("u.id"),
                val("email"),
                col("u.email"),
                val("name"),
                col("u.name"),
                val("avatar"),
                col("u.avatar"),
                val("role"),
                col("u.role"),
                val("locale"),
                col("u.locale"),
                val("timezone"),
                col("u.timezone"),
                val("preferences"),
                val(db::json(&json!({}))),
                val("created_at"),
                col("u.created_at"),
                val("last_login_at"),
                col("u.last_login_at"),
                val("deactivated_at"),
                col("u.deactivated_at"),
            ],
        ),
    );
    let group_member_count = scalar(
        Query::table("group_members")
            .alias("gm")
            .range(KeyRange::eq([col("g.id")]))
            .select("n", count()),
    );
    let group_json = when(
        col("g.id").is_null(),
        null(),
        call(
            Func::JsonObject,
            [
                val("id"),
                col("g.id"),
                val("name"),
                col("g.name"),
                val("description"),
                col("g.description"),
                val("is_default"),
                col("g.is_default"),
                val("member_count"),
                group_member_count,
            ],
        ),
    );
    let rows = db()
        .query(
            Query::table("space_members")
                .alias("sm")
                .index("space_members_space_idx", KeyRange::eq([space.str("id")]))
                .left_join(Query::table("users").alias("u").key([col("sm.user_id")]))
                .left_join(Query::table("groups").alias("g").key([col("sm.group_id")]))
                .select("id", col("sm.id"))
                .select("role", col("sm.role"))
                .select("user", user_json)
                .select("group", group_json)
                .order_by(col("sm.group_id").is_null())
                .order_by(coalesce([col("g.name"), col("u.name")]).lower())
                .order_by(col("sm.id")),
        )
        .await?;
    let list: Vec<Value> = rows
        .iter()
        .map(|r| {
            let mut member = Map::new();
            member.insert("id".into(), r.value("id"));
            member.insert("role".into(), r.value("role"));
            if let Some(member_user) = r.opt_json("user").filter(|u| !u.is_null()) {
                member.insert("user".into(), Value::Object(to_user(&UserRow::from_json(&member_user), Some(&user.id))));
            }
            if let Some(group) = r.opt_json("group").filter(|g| !g.is_null()) {
                member.insert("group".into(), to_group_json(&group));
            }
            Value::Object(member)
        })
        .collect();
    Ok(Value::Array(list).into())
}

async fn add_members(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space_id = space_by_id(&user.id, ctx.param("id")).await?.str("id");
    require_space_manager(&user, &space_id).await?;
    let body = input(read_json(ctx).await?);
    let Some(role) = body.one_of("role", ROLES)? else { return Err(bad_request("role is required")) };
    let user_ids = body.uuids("userIds", 25)?.unwrap_or_default();
    let group_ids = body.uuids("groupIds", 25)?.unwrap_or_default();
    if user_ids.is_empty() && group_ids.is_empty() {
        return Err(bad_request("userIds or groupIds is required"));
    }
    begin(async |tx| -> Result<()> {
        if !user_ids.is_empty() {
            let source = Query::table("users")
                .keys(user_ids.iter().map(|id| [id.as_str()]))
                .select("space_id", val(space_id.as_str()))
                .select("user_id", col("id"))
                .select("role", val(role.as_str()))
                .select("added_by", val(user.id.as_str()));
            tx.insert(
                Insert::into("space_members")
                    .columns(["space_id", "user_id", "role", "added_by"])
                    .from_query(source)
                    .on_conflict_update("space_members_user_key")
                    .update("role", excluded("role")),
            )
            .await?;
        }
        if !group_ids.is_empty() {
            let source = Query::table("groups")
                .keys(group_ids.iter().map(|id| [id.as_str()]))
                .select("space_id", val(space_id.as_str()))
                .select("group_id", col("id"))
                .select("role", val(role.as_str()))
                .select("added_by", val(user.id.as_str()));
            tx.insert(
                Insert::into("space_members")
                    .columns(["space_id", "group_id", "role", "added_by"])
                    .from_query(source)
                    .on_conflict_update("space_members_group_key")
                    .update("role", excluded("role")),
            )
            .await?;
        }
        Ok(())
    })
    .await?;
    let mut changed = user_ids;
    if !group_ids.is_empty() {
        let group_users = db()
            .query(Query::table("group_members").whole().filter(col("group_id").in_list(db::uuids(&group_ids))).select("user_id", col("user_id")))
            .await?;
        changed.extend(group_users.iter().map(|r| r.str("user_id")));
    }
    membership_changed(changed);
    empty()
}

async fn member_role(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space_id = space_by_id(&user.id, ctx.param("id")).await?.str("id");
    require_space_manager(&user, &space_id).await?;
    let body = input(read_json(ctx).await?);
    let member_id = body.uuid("memberId")?;
    let Some(role) = body.one_of("role", ROLES)? else { return Err(bad_request("role is required")) };
    begin(async |tx| -> Result<()> {
        let member = tx
            .first(Query::table("space_members").key([member_id.as_str()]).filter(col("space_id").eq(space_id.as_str())).columns(["id", "role"]))
            .await?;
        let Some(member) = member else { return Err(not_found("Space member")) };
        if member.str("role") == "admin" && role != "admin" {
            let admins = tx
                .first(
                    Query::table("space_members")
                        .index("space_members_space_idx", KeyRange::eq([space_id.as_str()]))
                        .filter(col("role").eq("admin"))
                        .select("admins", count()),
                )
                .await?
                .map_or(0, |r| r.i64("admins"));
            if admins <= 1 {
                return Err(forbidden_with("The last space admin cannot be demoted"));
            }
        }
        tx.update(Update::table("space_members").key([member_id.as_str()]).set("role", role.as_str())).await?;
        Ok(())
    })
    .await?;
    membership_changed(affected_users(&[member_id]).await?);
    empty()
}

async fn remove_member(ctx: &mut Ctx) -> Result<Reply> {
    let user = ctx.user().clone();
    let space_id = space_by_id(&user.id, ctx.param("id")).await?.str("id");
    require_space_manager(&user, &space_id).await?;
    let member_id = input(read_json(ctx).await?).uuid("memberId")?;
    let affected = affected_users(std::slice::from_ref(&member_id)).await?;
    begin(async |tx| -> Result<()> {
        let member = tx
            .first(Query::table("space_members").key([member_id.as_str()]).filter(col("space_id").eq(space_id.as_str())).columns(["id", "role"]))
            .await?;
        let Some(member) = member else { return Err(not_found("Space member")) };
        if member.str("role") == "admin" {
            let admins = tx
                .first(
                    Query::table("space_members")
                        .index("space_members_space_idx", KeyRange::eq([space_id.as_str()]))
                        .filter(col("role").eq("admin"))
                        .select("admins", count()),
                )
                .await?
                .map_or(0, |r| r.i64("admins"));
            if admins <= 1 {
                return Err(http_error(403, "forbidden", "The last space admin cannot be removed"));
            }
        }
        tx.delete(Delete::from("space_members").key([member_id.as_str()])).await?;
        Ok(())
    })
    .await?;
    membership_changed(affected);
    empty()
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/spaces", handler!(list)),
        get("/spaces/all", handler!(list_all)),
        post("/spaces", handler!(create)),
        get("/spaces/:space", handler!(show)),
        post("/spaces/:id/update", handler!(update)),
        post("/spaces/:id/delete", handler!(delete)),
        post("/spaces/:id/icon", handler!(icon)),
        post("/spaces/:id/icon/remove", handler!(remove_icon)),
        get("/spaces/:id/members", handler!(members)),
        post("/spaces/:id/members/add", handler!(add_members)),
        post("/spaces/:id/members/role", handler!(member_role)),
        post("/spaces/:id/members/remove", handler!(remove_member)),
    ]
}
