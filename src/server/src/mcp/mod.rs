//! An MCP server at `/mcp` through which an AI agent (Claude, ChatGPT,
//! Cursor, any MCP client) searches and reads the workspace as the person
//! who connected it, and the OAuth 2.1 authorization server it signs in
//! through.
//!
//! The person chooses, when they connect it, whether it only reads or also
//! edits: creates and changes pages and comments (`doc.read`, `doc.write`).
//! Its tools are in [`tools`], the JSON-RPC
//! endpoint in [`server`], and the sign-in in [`oauth`]: discovery
//! (RFC 9728, RFC 8414), dynamic client registration (RFC 7591), the
//! authorization-code grant with PKCE, and refresh. Clients, and the grants
//! people make them, are kept in the database ([`grants`]); a grant is a
//! session of its person's, so it ends whenever their sessions do, and they
//! can end it among their sessions.

pub mod config;
pub mod grants;
pub mod oauth;
mod page;
pub mod server;
pub mod tools;

use hyper::Response;

use crate::http::{Body, Ctx, Result};

/// The paths this module answers, lower-cased and without a trailing slash.
const RESOURCE_METADATA: &str = "/.well-known/oauth-protected-resource";
const RESOURCE_METADATA_FOR_MCP: &str = "/.well-known/oauth-protected-resource/mcp";
const AUTHORIZATION_SERVER_METADATA: &str = "/.well-known/oauth-authorization-server";
const REGISTER: &str = "/oauth/register";
const AUTHORIZE: &str = "/oauth/authorize";
const TOKEN: &str = "/oauth/token";
const MCP: &str = "/mcp";

fn normalized(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    match lower.strip_suffix('/') {
        Some(stripped) if !stripped.is_empty() => stripped.to_string(),
        _ => lower,
    }
}

/// Whether `path` is one this module answers, before the request is routed.
pub fn is_mcp_path(path: &str) -> bool {
    matches!(
        normalized(path).as_str(),
        RESOURCE_METADATA | RESOURCE_METADATA_FOR_MCP | AUTHORIZATION_SERVER_METADATA | REGISTER | AUTHORIZE | TOKEN | MCP
    )
}

/// Answers a request for one of this module's paths ([`is_mcp_path`]);
/// `user_id` is set once a request names who it acts for.
pub async fn handle(ctx: &mut Ctx, user_id: &mut Option<String>) -> Result<Response<Body>> {
    let path = normalized(&ctx.path);
    let method = ctx.method.clone();
    let get = method == "GET" || method == "HEAD";
    let post = method == "POST";
    Ok(match path.as_str() {
        RESOURCE_METADATA | RESOURCE_METADATA_FOR_MCP if get => oauth::protected_resource_metadata(),
        AUTHORIZATION_SERVER_METADATA if get => oauth::authorization_server_metadata(),
        REGISTER if post => oauth::register(ctx).await?,
        AUTHORIZE if get => oauth::authorize_page(ctx).await?,
        AUTHORIZE if post => oauth::authorize_decision(ctx).await?,
        TOKEN if post => oauth::token(ctx).await?,
        MCP if post => server::handle_post(ctx, user_id).await?,
        MCP => server::method_not_allowed(),
        REGISTER | TOKEN => oauth::method_not_allowed("POST"),
        AUTHORIZE => oauth::method_not_allowed("GET, POST"),
        _ => oauth::method_not_allowed("GET"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_paths_are_matched_without_case_or_a_trailing_slash() {
        for path in ["/mcp", "/MCP/", "/oauth/token", "/.well-known/oauth-protected-resource/mcp", "/oauth/authorize/"] {
            assert!(is_mcp_path(path), "{path}");
        }
        for path in ["/", "/mcpx", "/mcp/tools", "/oauth", "/api/mcp", "/oauth/authorize/sso", "/.well-known/openid-configuration"] {
            assert!(!is_mcp_path(path), "{path}");
        }
    }
}
