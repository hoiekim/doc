//! `/health`.

use serde_json::json;

use crate::db::{client, DbError};
use crate::handler;
use crate::http::{public_get, Ctx, Reply, Result, Route};

async fn health(_ctx: &mut Ctx) -> Result<Reply> {
    client().ping().await.map_err(DbError::from)?;
    Ok(json!({ "ok": true }).into())
}

pub fn routes() -> Vec<Route> {
    vec![public_get("/health", handler!(health))]
}
