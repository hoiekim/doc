//! Notifications (mentions, comments, page updates) and watching pages.

use hoie_database_client::{col, exists, list_of, now, scalar, Expr, Insert, KeyRange, Query, Update, Value as DbValue};
use serde_json::{json, Value};

use crate::common::text::page_path;
use crate::config::config;
use crate::db::db;
use crate::emails::{render_mail, Action};
use crate::http::Result;
use crate::logger;
use crate::mail::send_mail;
use crate::realtime::hub::emit_to_user;

/// The preference that switches a kind's emails off.
fn preference(kind: &str) -> &'static str {
    match kind {
        "comment.created" | "comment.reply" => "notifyComments",
        "comment.mention" => "notifyCommentMentions",
        "page.mention" => "notifyPageMentions",
        _ => "notifyPageUpdates",
    }
}

fn subject(kind: &str, actor: &str, title: &str) -> String {
    match kind {
        "comment.created" => format!("{actor} commented on {title}"),
        "comment.reply" => format!("{actor} replied to a comment on {title}"),
        "comment.mention" => format!("{actor} mentioned you in a comment on {title}"),
        "page.mention" => format!("{actor} mentioned you on {title}"),
        _ => format!("{actor} updated {title}"),
    }
}

pub struct NotifyInput<'a> {
    /// `comment.created`, `comment.reply`, `comment.mention`, `page.mention` or `page.updated`.
    pub kind: &'a str,
    pub recipient_ids: Vec<String>,
    pub actor_id: Option<&'a str>,
    pub page_id: &'a str,
    pub comment_id: Option<&'a str>,
    /// Plain-text excerpt included in the email body.
    pub excerpt: Option<&'a str>,
}

/// Creates notifications for recipients who are active and can read the page
/// (the actor is never notified), pushes realtime events and queues emails
/// according to each recipient's preferences. Returns who was notified.
pub async fn notify(input: NotifyInput<'_>) -> Result<Vec<String>> {
    let mut ids: Vec<String> = Vec::new();
    for id in &input.recipient_ids {
        if Some(id.as_str()) != input.actor_id && !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let Some(page) = db()
        .first(Query::table("pages").key([input.page_id]).filter(col("deleted_at").is_null()).columns(["space_id"]))
        .await?
    else {
        return Ok(Vec::new());
    };
    let space_id = page.str("space_id");
    let eligible = db()
        .query(
            Query::table("users")
                .alias("u")
                .keys(ids.iter().map(|id| [id.as_str()]))
                .filter(
                    col("u.deactivated_at").is_null().and(exists(
                        Query::table("space_members")
                            .alias("sm")
                            .index("space_members_space_idx", KeyRange::eq([space_id.as_str()]))
                            .filter(
                                col("sm.user_id").eq(col("u.id")).or(col("sm.group_id").in_list(list_of(
                                    Query::table("group_members")
                                        .alias("gm")
                                        .index("group_members_user_idx", KeyRange::eq([col("u.id")]))
                                        .columns(["group_id"]),
                                ))),
                            ),
                    )),
                )
                .columns(["id", "email", "preferences"]),
        )
        .await?;
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    let mut insert = Insert::into("notifications").columns(["user_id", "kind", "actor_id", "page_id", "comment_id"]);
    for user in &eligible {
        insert = insert.values([
            Expr::from(user.str("id")),
            Expr::from(input.kind),
            Expr::from(DbValue::from(input.actor_id)),
            Expr::from(input.page_id),
            Expr::from(DbValue::from(input.comment_id)),
        ]);
    }
    let inserted = db().insert(insert.returning(["id", "user_id"])).await?.rows;
    for row in &inserted {
        emit_to_user(&row.str("user_id"), &json!({ "kind": "notification" }));
    }

    let recipients: Vec<(String, String)> = inserted
        .iter()
        .filter_map(|row| {
            let user_id = row.str("user_id");
            let user = eligible.iter().find(|u| u.str("id") == user_id)?;
            if user.json("preferences").get(preference(input.kind)) != Some(&Value::Bool(false)) {
                Some((row.str("id"), user.str("email")))
            } else {
                None
            }
        })
        .collect();
    if !recipients.is_empty() {
        let mailed = async {
            let mut context_query = Query::table("pages")
                .alias("p")
                .key([input.page_id])
                .join(Query::table("spaces").alias("s").key([col("p.space_id")]))
                .select("title", col("p.title"))
                .select("slug_id", col("p.slug_id"))
                .select("space_slug", col("s.slug"));
            if let Some(actor_id) = input.actor_id {
                context_query = context_query.select("actor_name", scalar(Query::table("users").key([actor_id]).columns(["name"])));
            } else {
                context_query = context_query.select("actor_name", DbValue::Null);
            }
            let context = db().first(context_query).await?;
            let Some(context) = context else { return Ok(()) };
            let page_title = context.opt_str("title");
            let title = page_title.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| "Untitled".into());
            let actor = context.opt_str("actor_name").filter(|n| !n.is_empty()).unwrap_or_else(|| "Someone".into());
            let url = format!("{}{}", config().app_url, page_path(&context.str("space_slug"), page_title.as_deref(), &context.str("slug_id")));
            let line = subject(input.kind, &actor, &title);
            let mut paragraphs = vec![format!("{line}.")];
            if let Some(excerpt) = input.excerpt.filter(|e| !e.is_empty()) {
                paragraphs.push(excerpt.to_string());
            }
            for (_, email) in &recipients {
                send_mail(render_mail(email, &line, &paragraphs, Some(Action { label: "Open page", url: &url })));
            }
            db().update(
                Update::rows(Query::table("notifications").keys(recipients.iter().map(|(id, _)| [id.as_str()])))
                    .set("emailed_at", now()),
            )
            .await?;
            Ok::<(), crate::http::AppError>(())
        };
        if let Err(error) = mailed.await {
            logger::error("notification email failed", &error);
        }
    }
    Ok(inserted.iter().map(|row| row.str("user_id")).collect())
}

/// Adds page watchers, ignoring ones that already exist.
pub async fn watch_page(page_id: &str, user_ids: &[String]) -> Result<()> {
    let mut ids: Vec<String> = Vec::new();
    for id in user_ids {
        if !ids.contains(id) {
            ids.push(id.clone());
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    db().insert(
        Insert::into("watchers")
            .columns(["user_id", "page_id"])
            .from_query(
                Query::table("users")
                    .keys(ids.iter().map(|id| [id.as_str()]))
                    .select("user_id", col("id"))
                    .select("page_id", page_id),
            )
            .on_conflict_do_nothing_on("watchers_page_key"),
    )
    .await?;
    Ok(())
}
