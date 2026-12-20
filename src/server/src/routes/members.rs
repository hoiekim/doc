//! `/members/*`: the workspace's members, their roles and activation.

use hoie_database_client::{coalesce, col, count, like_escape, now, null, Db, Delete, Query, Update};
use serde_json::{json, Value};

use crate::auth::{revoke_user_sessions, AuthUser};
use crate::db::{self, begin, db, DbError, Row};
use crate::files::remove_image;
use crate::handler;
use crate::http::{bad_request, empty, forbidden_with, get, not_found, post, read_json, AppError, Ctx, Reply, Result, Route};
use crate::permissions::require_workspace_admin;
use crate::realtime::hub::{disconnect_user, membership_changed};
use crate::sso::require_locally_managed;
use crate::users::{find_user_by_id, sso_managed_field, to_member, to_user, UserRow};
use crate::validate::{input, min_max, Input};

const ROLES: &[&str] = &["owner", "admin", "member"];

/// Loads the target of an admin action, enforcing that admins never act on owners or themselves.
async fn target_user(actor: &AuthUser, user_id: &str, allow_self: bool) -> Result<UserRow> {
    require_workspace_admin(actor)?;
    let Some(target) = find_user_by_id(user_id).await? else { return Err(not_found("User")) };
    if !allow_self && target.id == actor.id {
        return Err(forbidden_with("You cannot do this to your own account"));
    }
    if target.role == "owner" && actor.role != "owner" {
        return Err(forbidden_with("Only owners can manage owners"));
    }
    Ok(target)
}

async fn list(ctx: &mut Ctx) -> Result<Reply> {
    let query = Input::query(ctx);
    let q = query.optional_string("query", min_max(0, 100))?.unwrap_or_default().to_lowercase();
    let limit = query.integer("limit", 1, 500)?.unwrap_or(50);
    let offset = query.integer("offset", 0, 1_000_000)?.unwrap_or(0);
    let mut users_query = Query::table("users").alias("u").whole();
    if !q.is_empty() {
        let like = db::text(&format!("%{}%", like_escape(&q)));
        users_query = users_query.filter(col("u.name").lower().like(like.clone()).or(col("u.email").lower().like(like)));
    }
    let result = db::client()
        .query(
            users_query
                .order_by(col("u.deactivated_at").is_not_null())
                .order_by(col("u.name").lower())
                .order_by(col("u.id"))
                .offset(offset as u64)
                .limit(limit as u64)
                .with_total(),
        )
        .await
        .map_err(DbError::from)?;
    let total = result.total().unwrap_or(result.len() as u64) as i64;
    let rows: Vec<Row> = result.into_vec().into_iter().map(Row::from).collect();
    // With single sign-on on, members linked to it are marked, so admins see why they can't change their role here.
    let viewer = &ctx.user().id;
    let items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let user = UserRow::from_row(row);
            let mut member = to_member(&user, viewer);
            sso_managed_field(&user, &mut member);
            Value::Object(member)
        })
        .collect();
    Ok(json!({ "items": items, "total": total }).into())
}

async fn role(ctx: &mut Ctx) -> Result<Reply> {
    let body = input(read_json(ctx).await?);
    let Some(role) = body.one_of("role", ROLES)? else { return Err(bad_request("role is required")) };
    let actor = ctx.user().clone();
    let target = target_user(&actor, &body.uuid("userId")?, true).await?;
    require_locally_managed(&target)?;
    if (role == "owner" || target.role == "owner") && actor.role != "owner" {
        return Err(forbidden_with("Only owners can grant or remove the owner role"));
    }
    let updated = begin(async |tx| -> Result<UserRow> {
        if target.role == "owner" && role != "owner" {
            let owners = tx
                .first(Query::table("users").whole().filter(col("role").eq("owner").and(col("deactivated_at").is_null())).select("owners", count()))
                .await?
                .map_or(0, |row| row.i64("owners"));
            if owners <= 1 {
                return Err(forbidden_with("The last owner cannot be demoted"));
            }
        }
        let row = tx
            .update(Update::table("users").key([target.id.as_str()]).set("role", role.as_str()).set("updated_at", now()).returning_all())
            .await?
            .first()
            .ok_or_else(|| AppError::other("the member disappeared while their role changed"))?;
        Ok(UserRow::from_row(&row))
    })
    .await?;
    Ok(json!({ "user": Value::Object(to_user(&updated, Some(&actor.id))) }).into())
}

async fn deactivate(ctx: &mut Ctx) -> Result<Reply> {
    let user_id = input(read_json(ctx).await?).uuid("userId")?;
    let target = target_user(ctx.user(), &user_id, false).await?;
    db().update(
        Update::table("users")
            .key([target.id.as_str()])
            .set("deactivated_at", coalesce([col("deactivated_at"), now()]))
            .set("updated_at", now()),
    )
    .await?;
    revoke_user_sessions(&target.id, None).await?;
    disconnect_user(&target.id);
    empty()
}

async fn activate(ctx: &mut Ctx) -> Result<Reply> {
    let user_id = input(read_json(ctx).await?).uuid("userId")?;
    let target = target_user(ctx.user(), &user_id, false).await?;
    db().update(Update::table("users").key([target.id.as_str()]).set("deactivated_at", null()).set("updated_at", now())).await?;
    empty()
}

async fn delete(ctx: &mut Ctx) -> Result<Reply> {
    let user_id = input(read_json(ctx).await?).uuid("userId")?;
    let target = target_user(ctx.user(), &user_id, false).await?;
    if target.role == "owner" {
        let owners = db()
            .first(Query::table("users").whole().filter(col("role").eq("owner")).select("owners", count()))
            .await?
            .map_or(0, |row| row.i64("owners"));
        if owners <= 1 {
            return Err(forbidden_with("The last owner cannot be deleted"));
        }
    }
    disconnect_user(&target.id);
    db().delete(Delete::from("users").key([target.id.as_str()])).await?;
    remove_image(target.avatar.as_deref()).await?;
    membership_changed(vec![target.id.clone()]);
    empty()
}

pub fn routes() -> Vec<Route> {
    vec![
        get("/members", handler!(list)),
        post("/members/role", handler!(role)),
        post("/members/deactivate", handler!(deactivate)),
        post("/members/activate", handler!(activate)),
        post("/members/delete", handler!(delete)),
    ]
}
