//! Workspace and space roles, and the checks routes reach data through.

use hoie_database_client::{case, col, list_of, max, scalar, val, Expr, KeyRange, Query};

use crate::auth::AuthUser;
use crate::db::db;
use crate::http::{forbidden, forbidden_with, not_found, Result};

fn rank(role: &str) -> u8 {
    match role {
        "admin" => 3,
        "writer" => 2,
        "reader" => 1,
        _ => 0,
    }
}

/// The role of a rank: 3 is admin, 2 writer, 1 reader.
pub fn rank_to_role(rank: Option<i64>) -> Option<&'static str> {
    match rank {
        Some(3) => Some("admin"),
        Some(2) => Some("writer"),
        Some(1) => Some("reader"),
        _ => None,
    }
}

/// Whether `role` is at least `min`.
pub fn has_role(role: Option<&str>, min: &str) -> bool {
    role.is_some_and(|role| rank(role) >= rank(min))
}

pub fn is_workspace_admin(user: &AuthUser) -> bool {
    user.role == "owner" || user.role == "admin"
}

pub fn require_workspace_admin(user: &AuthUser) -> Result<()> {
    if is_workspace_admin(user) {
        Ok(())
    } else {
        Err(forbidden_with("Only workspace admins can do this"))
    }
}

fn user_group_ids(user_id: &str) -> Expr {
    list_of(
        Query::table("group_members")
            .alias("gm")
            .index("group_members_user_idx", KeyRange::eq([user_id]))
            .select("group_id", col("gm.group_id")),
    )
}

/// Expression evaluating to the user's effective role rank (1–3, or null) in
/// the space referenced by `space_column`: the highest of direct and group grants.
pub fn role_rank(space_column: &str, user_id: &str) -> Expr {
    let rank_expr = case([(col("sm.role").eq("admin"), val(3)), (col("sm.role").eq("writer"), val(2))], 1);
    scalar(
        Query::table("space_members")
            .alias("sm")
            .index("space_members_space_idx", KeyRange::eq([col(space_column)]))
            .filter(col("sm.user_id").eq(user_id).or(col("sm.group_id").in_list(user_group_ids(user_id))))
            .select("rank", max(rank_expr)),
    )
}

fn readable_space_ids_query(user_id: &str) -> Query {
    Query::table("space_members")
        .alias("sm")
        .whole()
        .filter(col("sm.user_id").eq(user_id).or(col("sm.group_id").in_list(user_group_ids(user_id))))
        .select("space_id", col("sm.space_id"))
}

/// Expression evaluating to the ids of every space the user is a member of.
pub fn readable_space_ids(user_id: &str) -> Expr {
    list_of(readable_space_ids_query(user_id))
}

pub async fn space_role(user_id: &str, space_id: &str) -> Result<Option<&'static str>> {
    let row = db()
        .first(Query::table("spaces").alias("s").key([space_id]).select("rank", role_rank("s.id", user_id)))
        .await?;
    Ok(rank_to_role(row.and_then(|r| r.opt_i64("rank"))))
}

/// Fails with 404 when the user is not a member of the space (its existence is
/// not revealed) and 403 when their role is below `min`.
pub async fn require_space_role(user: &AuthUser, space_id: &str, min: &str) -> Result<&'static str> {
    let Some(role) = space_role(&user.id, space_id).await? else { return Err(not_found("Space")) };
    if !has_role(Some(role), min) {
        return Err(forbidden());
    }
    Ok(role)
}

/// Space management (settings, members, icon, deletion) is open to space
/// admins and to workspace admins, who manage every space.
pub async fn require_space_manager(user: &AuthUser, space_id: &str) -> Result<Option<&'static str>> {
    let row = db()
        .first(Query::table("spaces").alias("s").key([space_id]).select("id", col("s.id")).select("rank", role_rank("s.id", &user.id)))
        .await?;
    let Some(row) = row else { return Err(not_found("Space")) };
    let role = rank_to_role(row.opt_i64("rank"));
    if has_role(role, "admin") || is_workspace_admin(user) {
        return Ok(role);
    }
    if role.is_none() {
        return Err(not_found("Space"));
    }
    Err(forbidden())
}

pub async fn list_readable_space_ids(user_id: &str) -> Result<Vec<String>> {
    let rows = db().query(readable_space_ids_query(user_id).distinct()).await?;
    Ok(rows.iter().map(|row| row.str("space_id")).collect())
}
