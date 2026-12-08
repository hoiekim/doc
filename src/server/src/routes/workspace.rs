//! `/workspace/*`: the workspace's settings and logo.

use std::sync::OnceLock;

use hoie_database_client::{col, now, null, old, Query, Update};
use regex::Regex;
use serde_json::{json, Map, Value};

use crate::db::{self, db};
use crate::files::{remove_image, save_image};
use crate::handler;
use crate::http::{bad_request, form_file, post, public_get, read_form, read_json, Ctx, Reply, Result, Route};
use crate::jsutil::{is_integer, js_number, utf16_len};
use crate::permissions::require_workspace_admin;
use crate::spaces::get_workspace;
use crate::users::image_url;
use crate::validate::{input, max};

fn is_domain(value: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^([a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}$").expect("domain pattern"));
    (1..=253).contains(&utf16_len(value)) && re.is_match(value)
}

fn parse_settings(raw: &Map<String, Value>) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    if let Some(value) = raw.get("sharingDisabled") {
        if !value.is_boolean() {
            return Err(bad_request("settings.sharingDisabled must be a boolean"));
        }
        out.insert("sharingDisabled".into(), value.clone());
    }
    if let Some(days) = raw.get("trashRetentionDays") {
        let n = js_number(days);
        if !days.is_number() || !is_integer(days) || !(1.0..=3650.0).contains(&n) {
            return Err(bad_request("settings.trashRetentionDays must be an integer between 1 and 3650"));
        }
        out.insert("trashRetentionDays".into(), days.clone());
    }
    if let Some(value) = raw.get("defaultPageEditMode") {
        if value != "read" && value != "edit" {
            return Err(bad_request("settings.defaultPageEditMode must be read or edit"));
        }
        out.insert("defaultPageEditMode".into(), value.clone());
    }
    Ok(out)
}

async fn public_info(_ctx: &mut Ctx) -> Result<Reply> {
    let row = db().first(Query::table("workspace").key([1]).columns(["name", "logo"])).await?;
    Ok(match row {
        Some(row) => json!({ "name": row.str("name"), "logoUrl": image_url(row.opt_str("logo").as_deref()) }),
        None => json!({ "name": "", "logoUrl": null }),
    }
    .into())
}

async fn update(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let body = input(read_json(ctx).await?);
    let name = body.optional_string("name", max(100))?;
    let description = body.nullable_string("description", max(500))?;
    let domains = body
        .strings("emailDomains", 50, max(253))?
        .map(|list| list.iter().map(|d| d.to_lowercase()).map(|d| d.strip_prefix('@').map(str::to_string).unwrap_or(d)).collect::<Vec<_>>());
    if domains.as_ref().is_some_and(|list| list.iter().any(|d| !is_domain(d))) {
        return Err(bad_request("emailDomains must contain valid domain names"));
    }
    let settings = body.object("settings")?.map(parse_settings).transpose()?;
    let unique_domains = domains.map(|list| {
        let mut unique: Vec<String> = Vec::new();
        for domain in list {
            if !unique.contains(&domain) {
                unique.push(domain);
            }
        }
        db::texts(&unique)
    });
    let mut stmt = Update::table("workspace").key([1]).set("updated_at", now());
    if let Some(ref name) = name {
        stmt = stmt.set("name", db::text(name));
    }
    if description.is_given() {
        stmt = stmt.set("description", db::opt_text(description.into_option().as_deref()));
    }
    if let Some(domains) = unique_domains {
        stmt = stmt.set("email_domains", domains);
    }
    if let Some(settings) = settings {
        if !settings.is_empty() {
            stmt = stmt.set("settings", col("settings").json_merge(db::json(&Value::Object(settings))));
        }
    }
    db().update(stmt).await?;
    Ok(json!({ "workspace": get_workspace().await? }).into())
}

async fn logo(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let form = read_form(ctx, 11 * 1024 * 1024).await?;
    let name = save_image(&form_file(&form, "file")?, "workspace-logo", &ctx.user().id, None).await?;
    let previous = db()
        .update(
            Update::table("workspace")
                .key([1])
                .set("logo", db::text(&name))
                .set("updated_at", now())
                .returning_expr("logo", old("logo")),
        )
        .await?
        .first();
    remove_image(previous.and_then(|r| r.opt_str("logo")).as_deref()).await?;
    Ok(json!({ "workspace": get_workspace().await? }).into())
}

async fn remove_logo(ctx: &mut Ctx) -> Result<Reply> {
    require_workspace_admin(ctx.user())?;
    let previous = db()
        .update(
            Update::table("workspace")
                .key([1])
                .set("logo", null())
                .set("updated_at", now())
                .returning_expr("logo", old("logo")),
        )
        .await?
        .first();
    remove_image(previous.and_then(|r| r.opt_str("logo")).as_deref()).await?;
    Ok(json!({ "workspace": get_workspace().await? }).into())
}

pub fn routes() -> Vec<Route> {
    vec![
        public_get("/workspace/public", handler!(public_info)),
        post("/workspace/update", handler!(update)),
        post("/workspace/logo", handler!(logo)),
        post("/workspace/logo/remove", handler!(remove_logo)),
    ]
}
