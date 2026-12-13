//! `/health`.

use serde_json::json;

use crate::db::client;
use crate::handler;
use crate::http::{http_error, public_get, Ctx, Reply, Result, Route};
use crate::logger;

async fn health(_ctx: &mut Ctx) -> Result<Reply> {
    if let Err(error) = client().ping().await {
        logger::warn("health check failed", json!({ "error": error.to_string() }));
        return Err(http_error(503, "unavailable", "The database is unreachable"));
    }
    Ok(json!({ "ok": true }).into())
}

pub fn routes() -> Vec<Route> {
    vec![public_get("/health", handler!(health))]
}
