//! The connector's OAuth 2.1 authorization server: discovery, dynamic client
//! registration, the consent page, the token endpoint, and the check of the
//! bearer token every MCP request carries.

use std::sync::Arc;

use base64::Engine;
use hyper::Response;
use serde_json::{json, Map, Value};

use super::config::{base_url, is_allowed_redirect_uri, is_registered_redirect_uri, redirect_destination, resource};
use super::grants::{
    self, find_client, hold_consent, is_client_secret, is_valid_verifier, register_client, Access, Client, Consent, Issued, Origin, SCOPE_READ, SCOPE_WRITE,
};
use super::page::{render_consent, render_error, ConsentPage};
use crate::auth::{authenticate as browser_session, ProviderSession};
use crate::auth_client::{login_return_to, AuthClient, AuthError, StartLoginOptions};
use crate::config::config;
use crate::db::{db, text};
use crate::http::{full_body, parse_body_json, read_text, response, set_header, AppError, Body, Ctx, Result};
use crate::jsutil::{js_slice, js_trim};
use crate::logger;
use crate::ratelimit::{rate_limit, DEFAULT_LIMIT};
use crate::sso::{auth_client, login_failure, resolve_user};
use crate::users::{verify_password, UserRow};
use hoie_database_client::{col, KeyRange, Query};

const NAME: &str = "Doc";
const DEFAULT_CLIENT_NAME: &str = "An MCP client";
const MAX_CLIENT_NAME_CHARS: usize = 100;
const MAX_REDIRECT_URIS: usize = 10;
const MAX_STATE_LENGTH: usize = 2048;
/// The largest registration, consent form or token request read.
const FORM_LIMIT: usize = 64 * 1024;
/// Registrations a client address may make a minute: a connector registers once.
const REGISTER_LIMIT: u32 = 20;
/// Requests a client address may make to the token endpoint, or the consent page, a minute.
const OAUTH_LIMIT: u32 = 60;

/// The cookie a consent waiting on its provider sign-in travels in.
const CONSENT_COOKIE: &str = "__Host-mcp-consent";
/// The local path a connector's provider sign-in carries as where it returns
/// to. The callback sees it and finishes the consent instead of starting a
/// browser session; nothing is served there.
pub const SSO_RETURN_PATH: &str = "/oauth/authorize/sso";

const AUTH_METHOD_NONE: &str = "none";
const AUTH_METHOD_POST: &str = "client_secret_post";
const AUTH_METHOD_BASIC: &str = "client_secret_basic";

type Answer = Response<Body>;

fn json_answer(body: &Value, status: u16) -> Answer {
    response(
        status,
        &[("Content-Type", "application/json"), ("Cache-Control", "no-store"), ("X-Content-Type-Options", "nosniff")],
        full_body(body.to_string()),
    )
}

pub fn oauth_error(status: u16, error: &str, description: &str) -> Answer {
    json_answer(&json!({ "error": error, "error_description": description }), status)
}

pub fn method_not_allowed(allow: &str) -> Answer {
    let mut answer = oauth_error(405, "invalid_request", "Method not allowed.");
    set_header(&mut answer, "Allow", allow);
    answer
}

fn too_many() -> Answer {
    oauth_error(429, "temporarily_unavailable", "Too many requests. Try again in a minute.")
}

/// RFC 9728: where the MCP endpoint's tokens come from.
pub fn protected_resource_metadata() -> Answer {
    json_answer(
        &json!({
            "resource": resource(),
            "authorization_servers": [base_url()],
            "scopes_supported": [SCOPE_READ, SCOPE_WRITE],
            "bearer_methods_supported": ["header"],
            "resource_name": NAME,
        }),
        200,
    )
}

/// RFC 8414: the authorization server's endpoints and what they support.
pub fn authorization_server_metadata() -> Answer {
    let base = base_url();
    json_answer(
        &json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "scopes_supported": [SCOPE_READ, SCOPE_WRITE],
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_methods_supported": [AUTH_METHOD_NONE, AUTH_METHOD_POST, AUTH_METHOD_BASIC],
            "code_challenge_methods_supported": ["S256"],
            "authorization_response_iss_parameter_supported": true,
        }),
        200,
    )
}

/// The strings of a JSON array field, or `Err` when it is present and not one.
fn string_list(body: &Map<String, Value>, key: &str) -> std::result::Result<Option<Vec<String>>, ()> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items.iter().map(|item| item.as_str().map(str::to_string).ok_or(())).collect::<std::result::Result<_, _>>().map(Some),
        Some(_) => Err(()),
    }
}

/// A client name fit to show: control characters dropped, trimmed, at most
/// [`MAX_CLIENT_NAME_CHARS`].
fn clean_client_name(name: Option<&str>) -> String {
    let cleaned: String = name.unwrap_or("").chars().filter(|c| !c.is_control()).take(MAX_CLIENT_NAME_CHARS).collect();
    let cleaned = js_trim(&cleaned);
    if cleaned.is_empty() {
        DEFAULT_CLIENT_NAME.to_string()
    } else {
        cleaned.to_string()
    }
}

/// What a registration asked for, once checked.
#[derive(Debug, PartialEq)]
struct Registration {
    name: String,
    redirect_uris: Vec<String>,
    auth: &'static str,
}

fn check_registration(body: &Map<String, Value>) -> std::result::Result<Registration, (&'static str, &'static str)> {
    let invalid = |description| Err(("invalid_client_metadata", description));
    let Ok(Some(redirect_uris)) = string_list(body, "redirect_uris") else {
        return Err(("invalid_redirect_uri", "redirect_uris must list at least one URI."));
    };
    if redirect_uris.is_empty() || redirect_uris.len() > MAX_REDIRECT_URIS {
        return Err(("invalid_redirect_uri", "redirect_uris must list one to ten URIs."));
    }
    if let Some(refused) = redirect_uris.iter().find(|uri| !is_allowed_redirect_uri(uri)) {
        logger::info_with("MCP client registration refused a redirect URI", json!({ "redirect_uri": js_slice(refused, 0, Some(200)) }));
        return Err(("invalid_redirect_uri", "This server does not send authorization codes to that redirect URI."));
    }
    let auth = match body.get("token_endpoint_auth_method") {
        None | Some(Value::Null) => AUTH_METHOD_NONE,
        Some(Value::String(method)) => match method.as_str() {
            AUTH_METHOD_NONE => AUTH_METHOD_NONE,
            AUTH_METHOD_POST => AUTH_METHOD_POST,
            AUTH_METHOD_BASIC => AUTH_METHOD_BASIC,
            _ => return invalid("Unsupported token_endpoint_auth_method."),
        },
        Some(_) => return invalid("Unsupported token_endpoint_auth_method."),
    };
    match string_list(body, "grant_types") {
        Ok(None) => {}
        Ok(Some(grants)) if grants.iter().all(|grant| grant == "authorization_code" || grant == "refresh_token") => {}
        _ => return invalid("Only the authorization_code and refresh_token grants are supported."),
    }
    match string_list(body, "response_types") {
        Ok(None) => {}
        Ok(Some(types)) if types.iter().all(|kind| kind == "code") => {}
        _ => return invalid("Only the code response type is supported."),
    }
    let name = match body.get("client_name") {
        None | Some(Value::Null) => clean_client_name(None),
        Some(Value::String(name)) => clean_client_name(Some(name)),
        Some(_) => return invalid("client_name must be a string."),
    };
    Ok(Registration { name, redirect_uris, auth })
}

/// `POST /oauth/register`: RFC 7591 dynamic client registration.
pub async fn register(ctx: &mut Ctx) -> Result<Answer> {
    if rate_limit("mcp-register", &ctx.ip, REGISTER_LIMIT).is_err() {
        return Ok(too_many());
    }
    let is_json = ctx.header("content-type").and_then(|value| value.split(';').next().map(|media| media.trim().eq_ignore_ascii_case("application/json"))).unwrap_or(false);
    if !is_json {
        return Ok(oauth_error(415, "invalid_client_metadata", "The registration must be sent as application/json."));
    }
    let text = match read_text(ctx, FORM_LIMIT).await {
        Ok(text) => text,
        Err(AppError::Http(error)) => return Ok(oauth_error(error.status, "invalid_client_metadata", &error.message)),
        Err(error) => return Err(error),
    };
    let Some(Value::Object(body)) = parse_body_json(text.as_bytes()) else {
        return Ok(oauth_error(400, "invalid_client_metadata", "The registration must be a JSON object."));
    };
    let registration = match check_registration(&body) {
        Ok(registration) => registration,
        Err((error, description)) => return Ok(oauth_error(400, error, description)),
    };
    let confidential = registration.auth != AUTH_METHOD_NONE;
    let (client_id, secret) = register_client(&registration.name, &registration.redirect_uris, confidential).await?;
    logger::info_with("MCP client registered", json!({ "component": "mcp", "client_id": client_id, "client": registration.name }));
    let issued_at = chrono::Utc::now().timestamp();
    let mut answer = json!({
        "client_id": client_id,
        "client_id_issued_at": issued_at,
        "client_name": registration.name,
        "redirect_uris": registration.redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": registration.auth,
        "scope": Access::Write.scope(),
    });
    if let Some(secret) = secret {
        answer["client_secret"] = Value::String(secret);
        answer["client_secret_expires_at"] = json!(0);
    }
    Ok(json_answer(&answer, 201))
}

/// Why an authorization request is refused.
#[derive(Debug, Clone, PartialEq)]
enum Refusal {
    /// The client or its redirect URI is not one to send the browser back
    /// to: shown on a page of our own.
    Page(String),
    /// Sent back to the client (RFC 6749 §4.1.2.1).
    Redirect { redirect_uri: String, state: Option<String>, error: &'static str, description: &'static str },
}

/// The parameters an authorization request carries, and the consent form posts back.
const AUTHORIZE_PARAMS: [&str; 8] =
    ["response_type", "client_id", "redirect_uri", "state", "code_challenge", "code_challenge_method", "scope", "resource"];

/// Request parameters, decoded, in order.
type Params = [(String, String)];

fn param(params: &Params, name: &str) -> Option<String> {
    params.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone())
}

/// The first of `names` that `params` carries more than once (RFC 6749 §3.1:
/// a parameter must not be repeated).
fn repeated<'a>(params: &Params, names: &[&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|name| params.iter().filter(|(key, _)| key == name).count() > 1)
}

fn without_trailing_slash(value: &str) -> &str {
    value.strip_suffix('/').unwrap_or(value)
}

/// Checks an authorization request against its client, `None` when the
/// client is not registered (or was forgotten).
fn check_authorize(params: &Params, client: Option<Client>) -> std::result::Result<Consent, Refusal> {
    let get = |name: &str| param(params, name);
    if get("client_id").is_none_or(|id| id.is_empty()) {
        return Err(Refusal::Page("The request names no client.".into()));
    }
    let Some(client) = client else {
        return Err(Refusal::Page("This client is not registered here. Remove the connector and add it again.".into()));
    };
    let given = get("redirect_uri").filter(|uri| !uri.is_empty());
    let redirect_given = given.is_some();
    let redirect_uri = match given {
        Some(uri) => uri,
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        None => return Err(Refusal::Page("The request names no redirect URI.".into())),
    };
    if !is_registered_redirect_uri(&client.redirect_uris, &redirect_uri) || !is_allowed_redirect_uri(&redirect_uri) {
        return Err(Refusal::Page("The redirect URI is not one this client registered.".into()));
    }

    let state = get("state");
    let refuse = |error, description| Err(Refusal::Redirect { redirect_uri: redirect_uri.clone(), state: state.clone(), error, description });
    if state.as_ref().is_some_and(|state| state.len() > MAX_STATE_LENGTH) {
        return refuse("invalid_request", "state is too long.");
    }
    if get("response_type").as_deref() != Some("code") {
        return refuse("unsupported_response_type", "Only the code response type is supported.");
    }
    let challenge = get("code_challenge").unwrap_or_default();
    if get("code_challenge_method").as_deref() != Some("S256") || !is_valid_verifier(&challenge) {
        return refuse("invalid_request", "PKCE with the S256 method is required.");
    }
    let Some(access) = requested_access(get("scope").as_deref()) else {
        return refuse("invalid_scope", "The scopes are doc.read and doc.write.");
    };
    if let Some(requested) = get("resource").filter(|resource| !resource.is_empty()) {
        let requested = without_trailing_slash(&requested);
        if requested != resource() && requested != base_url() {
            return refuse("invalid_target", "This server issues tokens for its own MCP endpoint only.");
        }
    }
    Ok(Consent { client_id: client.id, client_name: client.name, redirect_uri, state, code_challenge: challenge, redirect_given, access })
}

/// What a request's `scope` asks for: writing when it names `doc.write`,
/// otherwise reading. `None` when it names a scope this server lacks.
fn requested_access(scope: Option<&str>) -> Option<Access> {
    let mut access = Access::Read;
    for requested in scope.unwrap_or_default().split(' ') {
        match requested {
            "" | SCOPE_READ => {}
            SCOPE_WRITE => access = Access::Write,
            _ => return None,
        }
    }
    Some(access)
}

async fn parse_authorize(params: &Params) -> Result<std::result::Result<Consent, Refusal>> {
    if let Some(name) = repeated(params, &AUTHORIZE_PARAMS) {
        return Ok(Err(Refusal::Page(format!("The request repeats {name}."))));
    }
    let client = match param(params, "client_id").filter(|id| !id.is_empty()) {
        Some(id) => find_client(&id).await?,
        None => None,
    };
    Ok(check_authorize(params, client))
}

/// `redirect_uri` with `pairs` added to its query.
fn with_query(redirect_uri: &str, pairs: &[(&str, &str)]) -> String {
    match url::Url::parse(redirect_uri) {
        Ok(mut url) => {
            {
                let mut query = url.query_pairs_mut();
                for (key, value) in pairs {
                    query.append_pair(key, value);
                }
            }
            url.to_string()
        }
        // Registered URIs were parsed when they were checked; unreachable.
        Err(_) => redirect_uri.to_string(),
    }
}

fn redirect(location: &str, cookies: &[String]) -> Answer {
    let mut answer = response(302, &[("Location", location), ("Cache-Control", "no-store")], full_body(""));
    for cookie in cookies {
        crate::http::append_header(&mut answer, "Set-Cookie", cookie);
    }
    answer
}

/// Back to the client with an error (RFC 6749 §4.1.2.1), naming this
/// server as `iss` (RFC 9207).
fn error_redirect(redirect_uri: &str, state: Option<&str>, error: &str, description: &str, cookies: &[String]) -> Answer {
    let iss = base_url();
    let mut pairs = vec![("error", error), ("error_description", description)];
    if let Some(state) = state {
        pairs.push(("state", state));
    }
    pairs.push(("iss", &iss));
    redirect(&with_query(redirect_uri, &pairs), cookies)
}

fn refusal_response(refusal: Refusal) -> Answer {
    match refusal {
        Refusal::Page(message) => html(render_error(&message), 400, &[]),
        Refusal::Redirect { redirect_uri, state, error, description } => error_redirect(&redirect_uri, state.as_deref(), error, description, &[]),
    }
}

/// The origin of a URL, which the consent page's form may navigate to.
fn origin_of(uri: &str) -> Option<String> {
    let origin = url::Url::parse(uri).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// The `form-action` source that lets a form's answer redirect to `uri`: its
/// origin, or for an app's own scheme (`cursor://…`), the scheme.
fn form_action_source(uri: &str) -> Option<String> {
    let parsed = url::Url::parse(uri).ok()?;
    match parsed.scheme() {
        // A CSP source cannot name an IPv6 address: a client on `[::1]`
        // gets its scheme, which the form's own redirect alone can use.
        "http" | "https" if matches!(parsed.host(), Some(url::Host::Ipv6(_))) => Some(format!("{}:", parsed.scheme())),
        "http" | "https" => origin_of(uri),
        scheme => Some(format!("{scheme}:")),
    }
}

/// The page's policy: no script, its own inline style, and a form that may
/// lead to these URLs' origins besides this one. `form-action` governs every
/// redirect a submitted form's answer goes through.
fn content_security_policy(urls: &[&str]) -> String {
    let mut form_action = "'self'".to_string();
    for source in urls.iter().filter_map(|url| form_action_source(url)) {
        if !form_action.split(' ').any(|existing| existing == source) {
            form_action.push(' ');
            form_action.push_str(&source);
        }
    }
    format!("default-src 'none'; style-src 'unsafe-inline'; form-action {form_action}; frame-ancestors 'none'; base-uri 'none'")
}

fn html(body: String, status: u16, form_targets: &[&str]) -> Answer {
    response(
        status,
        &[
            ("Content-Type", "text/html; charset=utf-8"),
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
            // Not `no-referrer`: under it a browser sends `Origin: null` with
            // the form's post, and a browser without `Sec-Fetch-Site` could
            // never prove the post came from here (`is_same_origin_post`).
            // Other origins still get no referrer.
            ("Referrer-Policy", "same-origin"),
            ("Content-Security-Policy", &content_security_policy(form_targets)),
        ],
        full_body(body),
    )
}

/// Where the provider's sign-in page is, while single sign-on is on and the
/// provider can be reached.
async fn provider_sign_in_url() -> Option<String> {
    auth_client()?.authorization_endpoint().await.ok()
}

/// The account this browser is signed in to with a password, if any. A
/// session that came from single sign-on is not one: with single sign-on on,
/// Allow signs in at the provider for the grant alone.
async fn password_session_user(ctx: &mut Ctx) -> Result<Option<UserRow>> {
    // An API key has no session, so it signs nobody in here.
    let Some(lookup) = browser_session(&ctx.headers).await? else { return Ok(None) };
    if let Some(cookie) = lookup.refreshed_cookie {
        ctx.cookies.push(cookie);
    }
    Ok(lookup.session.filter(|session| session.auth_sid.is_none()).map(|_| lookup.user))
}

fn carried_params(params: &Params) -> Vec<(&'static str, String)> {
    AUTHORIZE_PARAMS.iter().filter_map(|name| param(params, name).map(|value| (*name, value))).collect()
}

async fn consent_response(ctx: &mut Ctx, consent: &Consent, params: &Params, error: Option<&str>, status: u16) -> Result<Answer> {
    let sso_on = config().sso.is_some();
    // The browser's session is what Allow uses only while single sign-on is
    // off and the fields are left empty; after a failed attempt, the fields
    // stay so it can be tried again.
    let signed_in_as = if !sso_on && error.is_none() { password_session_user(ctx).await?.map(|user| user.email) } else { None };
    let redirect_host = redirect_destination(&consent.redirect_uri);
    let provider = if sso_on { provider_sign_in_url().await } else { None };
    let carried = carried_params(params);
    let page = ConsentPage {
        params: &carried,
        client_name: &consent.client_name,
        redirect_host: &redirect_host,
        signed_in_as: signed_in_as.as_deref(),
        password_form: config().local_login,
        sso: sso_on,
        access: consent.access,
        error,
    };
    // Allowing with single sign-on goes through the provider's sign-in page.
    let targets = [consent.redirect_uri.as_str(), provider.as_deref().unwrap_or_default()];
    Ok(html(render_consent(&page), status, &targets))
}

/// `GET /oauth/authorize`: the consent page.
pub async fn authorize_page(ctx: &mut Ctx) -> Result<Answer> {
    if rate_limit("mcp-authorize", &ctx.ip, OAUTH_LIMIT).is_err() {
        return Ok(html(render_error("Too many requests. Try again in a minute."), 429, &[]));
    }
    let params = ctx.query.clone();
    match parse_authorize(&params).await? {
        Ok(consent) => consent_response(ctx, &consent, &params, None, 200).await,
        // Registration is open, so a request nobody has seen yet goes back to
        // no redirect URI: that would make this origin a redirector to any
        // address someone registers (RFC 9700 §4.11.2). Only the person's
        // own answer on the page sends the browser to the client.
        Err(Refusal::Page(message)) => Ok(html(render_error(&message), 400, &[])),
        Err(Refusal::Redirect { description, .. }) => Ok(html(render_error(description), 400, &[])),
    }
}

fn is_form(ctx: &Ctx) -> bool {
    ctx.header("content-type")
        .and_then(|value| value.split(';').next().map(|media| media.trim().eq_ignore_ascii_case("application/x-www-form-urlencoded")))
        .unwrap_or(false)
}

async fn read_form(ctx: &mut Ctx) -> Result<std::result::Result<Vec<(String, String)>, Answer>> {
    if !is_form(ctx) {
        return Ok(Err(oauth_error(415, "invalid_request", "Expected a form body.")));
    }
    match read_text(ctx, FORM_LIMIT).await {
        Ok(text) => Ok(Ok(url::form_urlencoded::parse(text.as_bytes()).into_owned().collect())),
        Err(AppError::Http(error)) => Ok(Err(oauth_error(error.status, "invalid_request", &error.message))),
        Err(error) => Err(error),
    }
}

/// The account a consent form's email and password sign in, under the
/// rules and limits of the app's password sign-in (`POST /api/auth/login`).
enum PasswordSignIn {
    User(UserRow),
    Refused,
    Limited,
}

async fn sign_in_with_password(ctx: &Ctx, email: &str, password: &str) -> Result<PasswordSignIn> {
    if rate_limit("login", &ctx.ip, DEFAULT_LIMIT).is_err() {
        return Ok(PasswordSignIn::Limited);
    }
    let email = js_trim(email).to_lowercase();
    // As at the app's sign-in: while single sign-on is on, an account linked
    // to the provider signs in only through it.
    let mut query = Query::table("users").index("users_email_key", KeyRange::eq([text(&email)]));
    if config().sso.is_some() {
        query = query.filter(col("auth_sub").is_null());
    }
    let user = db().first(query).await?.map(|row| UserRow::from_row(&row));
    let valid = verify_password(password, user.as_ref().and_then(|user| user.password_hash.as_deref())).await;
    Ok(match user.filter(|user| valid && user.deactivated_at.is_none()) {
        Some(user) => PasswordSignIn::User(user),
        None => PasswordSignIn::Refused,
    })
}

/// Whether a form post came from a page of this site: `Sec-Fetch-Site:
/// same-origin`, or, from a browser that sends no `Sec-Fetch-Site`, an
/// `Origin` that is this site's. A post with neither is refused.
fn is_same_origin_post(ctx: &Ctx) -> bool {
    match ctx.header("sec-fetch-site") {
        Some(site) => site == "same-origin",
        None => ctx.header("origin").is_some_and(|origin| Some(origin) == origin_of(&base_url())),
    }
}

fn origin(ctx: &Ctx) -> (Option<String>, String) {
    (ctx.header("user-agent").map(|ua| js_slice(&ua, 0, Some(500))), ctx.ip.clone())
}

/// `POST /oauth/authorize`: the consent page's answer.
pub async fn authorize_decision(ctx: &mut Ctx) -> Result<Answer> {
    // Only the consent page itself posts here. Allowing with single sign-on
    // reads no session cookie, so the request has to prove it came from this
    // site: `Sec-Fetch-Site`, or where a browser sends none, `Origin`.
    if !is_same_origin_post(ctx) {
        return Ok(html(render_error("The request did not come from this site's consent page."), 403, &[]));
    }
    if rate_limit("mcp-authorize", &ctx.ip, OAUTH_LIMIT).is_err() {
        return Ok(html(render_error("Too many requests. Try again in a minute."), 429, &[]));
    }
    let form = match read_form(ctx).await? {
        Ok(form) => form,
        Err(refused) => return Ok(refused),
    };
    let mut consent = match parse_authorize(&form).await? {
        Ok(consent) => consent,
        Err(refusal) => return Ok(refusal_response(refusal)),
    };

    match param(&form, "decision").as_deref() {
        Some("allow") => {}
        Some("deny") => {
            return Ok(error_redirect(&consent.redirect_uri, consent.state.as_deref(), "access_denied", "The user did not allow access.", &[]));
        }
        _ => return Ok(html(render_error("The form was not answered."), 400, &[])),
    }
    // What the person chose, whatever the client asked for. A page served
    // before connectors could write has no choice on it, and reads.
    consent.access = match param(&form, "access") {
        _ if repeated(&form, &["access"]).is_some() => return Ok(html(render_error("The form was not answered."), 400, &[])),
        None => Access::Read,
        Some(name) => match Access::from_name(&name) {
            Some(access) => access,
            None => return Ok(html(render_error("The form was not answered."), 400, &[])),
        },
    };

    // The page's single sign-on button posts `allow` to `?via=sso`, so that a
    // copy of the server from before the button, during a rolling deploy,
    // reads it as Allow: single sign-on there too when the fields are empty,
    // a password sign-in when they are filled.
    if param(&ctx.query, "via").as_deref() == Some("sso") {
        // Whatever the fields hold: the person chose the provider.
        if config().sso.is_some() {
            return start_sso_consent(ctx, &consent, &form).await;
        }
        return consent_response(ctx, &consent, &form, Some("Single sign-on is not available. Sign in another way."), 400).await;
    }
    let local_login = config().local_login;
    let email = param(&form, "email").filter(|value| !js_trim(value).is_empty());
    let password = param(&form, "password").filter(|value| !value.is_empty());
    // Filled-in fields sign in with a password. Empty ones mean single
    // sign-on while it is on (as a page from before its button posted it),
    // and otherwise the browser's password session.
    let user = match (email, password) {
        (Some(email), Some(password)) if local_login => match sign_in_with_password(ctx, &email, &password).await? {
            PasswordSignIn::User(user) => user,
            PasswordSignIn::Refused => return consent_response(ctx, &consent, &form, Some("Invalid credentials."), 401).await,
            PasswordSignIn::Limited => {
                return consent_response(ctx, &consent, &form, Some("Too many sign-in attempts. Try again in a minute."), 429).await;
            }
        },
        (Some(_), None) | (None, Some(_)) if local_login => {
            return consent_response(ctx, &consent, &form, Some("Enter both your email and password."), 401).await;
        }
        // A sign-in at the provider made for this grant alone, whether or not
        // this browser is signed in.
        _ if config().sso.is_some() => return start_sso_consent(ctx, &consent, &form).await,
        _ => match password_session_user(ctx).await? {
            Some(user) => user,
            None => {
                let message = if local_login { "Sign in to continue: enter your email and password." } else { "Sign in to continue." };
                return consent_response(ctx, &consent, &form, Some(message), 401).await;
            }
        },
    };

    let (user_agent, ip) = origin(ctx);
    let code = grants::start_grant(&user.id, &consent, None, &Origin { user_agent: user_agent.as_deref(), ip: &ip }).await?;
    logger::info_with(
        "MCP connector authorized",
        json!({ "component": "mcp", "user_id": user.id, "client": consent.client_name, "via": grants::VIA_PASSWORD, "access": consent.access.name() }),
    );
    let mut answer = redirect(&code_redirect(&consent.redirect_uri, &code, consent.state.as_deref()), &[]);
    for cookie in &ctx.cookies {
        crate::http::append_header(&mut answer, "Set-Cookie", cookie);
    }
    Ok(answer)
}

/// Where the browser goes back to the client with a code.
fn code_redirect(redirect_uri: &str, code: &str, state: Option<&str>) -> String {
    let iss = base_url();
    let mut pairs = vec![("code", code)];
    if let Some(state) = state {
        pairs.push(("state", state));
    }
    pairs.push(("iss", &iss));
    with_query(redirect_uri, &pairs)
}

fn consent_cookie(value: &str, max_age: i64) -> String {
    format!("{CONSENT_COOKIE}={value}; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age={max_age}")
}

/// Allow, with single sign-on: keeps the consent until the provider's
/// sign-in comes back to the callback ([`sso_callback`]), and sends the
/// browser to the provider.
async fn start_sso_consent(ctx: &mut Ctx, consent: &Consent, form: &Params) -> Result<Answer> {
    let Some(auth) = auth_client() else {
        return consent_response(ctx, consent, form, Some("Sign in to continue."), 401).await;
    };
    // A fresh sign-in, never a silent one, so the provider's page confirms
    // the account the connection is for.
    let options = StartLoginOptions { return_to: Some(SSO_RETURN_PATH.into()), prompt: Some("login".into()), ..Default::default() };
    let started = match auth.start_login(options).await {
        Ok(started) => started,
        Err(error) => {
            let message = if matches!(error, AuthError::Unavailable(_)) {
                "The sign-in service cannot be reached. Try again later."
            } else {
                logger::error("starting a connector's single sign-on failed", &error.message());
                "Single sign-on failed. Try again later."
            };
            return consent_response(ctx, consent, form, Some(message), 503).await;
        }
    };
    let login_state = url::Url::parse(&started.redirect_url)
        .ok()
        .and_then(|url| url.query_pairs().find(|(name, _)| name == "state").map(|(_, value)| value.into_owned()))
        .unwrap_or_default();
    let held = hold_consent(consent, &login_state).await?;
    Ok(redirect(&started.redirect_url, &[started.login_cookie, consent_cookie(&held, grants::CODE_LIFETIME_S)]))
}

/// Whether `return_to`, as a sign-in carries it, is the connector's return
/// path. A browser sign-in may not ask for it (`GET /api/auth/login`).
pub fn is_connector_return_path(return_to: &str) -> bool {
    let path = return_to.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase();
    without_trailing_slash(&path) == SSO_RETURN_PATH
}

/// Whether the sign-in coming back to the callback was started for a
/// connector's consent.
pub fn is_connector_sign_in(ctx: &Ctx) -> bool {
    login_return_to(ctx.header("cookie").as_deref()).is_some_and(|path| is_connector_return_path(&path))
}

/// `GET /api/auth/callback` for a sign-in [`start_sso_consent`] started:
/// keeps what the provider gave in the grant's own row and sends the browser
/// back to the client with a code, or with the error when the sign-in did
/// not complete. The browser's own session, if any, is left as it was.
pub async fn sso_callback(ctx: &mut Ctx, auth: Arc<AuthClient>) -> Result<Answer> {
    let cookie = ctx.header("cookie");
    let mut clear = vec![consent_cookie("", 0)];
    let finished = auth.finish_login(cookie.as_deref(), &ctx.query).await;
    if let Ok(login) = &finished {
        clear.push(login.clear_cookie.clone());
    } else {
        clear.push("__Host-login=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0".into());
    }
    let held = crate::auth::read_cookie(&ctx.headers, CONSENT_COOKIE).unwrap_or_default();
    let login_state = param(&ctx.query, "state").unwrap_or_default();
    let consent = if login_state.is_empty() { None } else { grants::take_consent(&held, &login_state).await? };
    let Some(consent) = consent.filter(|consent| is_allowed_redirect_uri(&consent.redirect_uri)) else {
        let message = "The connection request has expired. Start connecting again from the app you were connecting.";
        let mut answer = html(render_error(message), 400, &[]);
        for cookie in &clear {
            crate::http::append_header(&mut answer, "Set-Cookie", cookie);
        }
        return Ok(answer);
    };
    let refuse = |error: &str, description: &str| error_redirect(&consent.redirect_uri, consent.state.as_deref(), error, description, &clear);

    let login = match finished {
        Ok(login) => login,
        Err(error) => {
            let (error, description) = match login_failure(&error) {
                "unavailable" => ("temporarily_unavailable", "The sign-in service cannot be reached."),
                "access_denied" => ("access_denied", "The user did not sign in."),
                _ => ("server_error", "Single sign-on failed."),
            };
            logger::info_with("A connector's single sign-on did not complete", json!({ "component": "mcp", "reason": error }));
            return Ok(refuse(error, description));
        }
    };
    let user = match resolve_user(&login.claims, &login.id_claims).await? {
        Ok(user) if user.deactivated_at.is_none() => user,
        _ => return Ok(refuse("access_denied", "Single sign-on did not sign in an account that can connect.")),
    };
    // Without one, nothing could re-check the grant with the provider.
    let Some(refresh_token) = login.refresh_token.clone().filter(|token| !token.is_empty()) else {
        logger::warn("A connector's single sign-on came back without a refresh token", json!({ "component": "mcp" }));
        return Ok(refuse("server_error", "The sign-in service gave nothing to keep access checked with."));
    };
    let provider = ProviderSession { sid: login.claims.sid.clone(), refresh_token: Some(refresh_token) };
    let (user_agent, ip) = origin(ctx);
    let code = grants::start_grant(&user.id, &consent, Some(provider), &Origin { user_agent: user_agent.as_deref(), ip: &ip }).await?;
    logger::info_with(
        "MCP connector authorized",
        json!({ "component": "mcp", "user_id": user.id, "client": consent.client_name, "via": grants::VIA_SSO, "access": consent.access.name() }),
    );
    Ok(redirect(&code_redirect(&consent.redirect_uri, &code, consent.state.as_deref()), &clear))
}

/// The credentials a token request presents: `Authorization: Basic`, or the form's fields.
fn client_credentials(ctx: &Ctx, form: &Params) -> std::result::Result<(Option<String>, Option<String>, bool), ()> {
    let basic = ctx.header("authorization").and_then(|value| {
        let (scheme, rest) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("basic").then(|| rest.trim().to_string())
    });
    let Some(basic) = basic else {
        return Ok((param(form, "client_id"), param(form, "client_secret"), false));
    };
    let decoded = base64::engine::general_purpose::STANDARD.decode(basic).map_err(|_| ())?;
    let decoded = String::from_utf8(decoded).map_err(|_| ())?;
    let (id, secret) = decoded.split_once(':').ok_or(())?;
    // RFC 6749 §2.3.1: both are form-encoded before they are joined.
    let decode = |value: &str| url::form_urlencoded::parse(format!("v={value}").as_bytes()).next().map(|(_, v)| v.into_owned());
    Ok((decode(id), decode(secret), true))
}

fn invalid_client(basic: bool) -> Answer {
    let mut answer = oauth_error(401, "invalid_client", "Client authentication failed.");
    if basic {
        set_header(&mut answer, "WWW-Authenticate", "Basic realm=\"Doc\"");
    }
    answer
}

/// `POST /oauth/token`: redeems a code, or a refresh token, for tokens.
pub async fn token(ctx: &mut Ctx) -> Result<Answer> {
    if rate_limit("mcp-token", &ctx.ip, OAUTH_LIMIT).is_err() {
        return Ok(too_many());
    }
    let form = match read_form(ctx).await? {
        Ok(form) => form,
        Err(refused) => return Ok(refused),
    };
    const TOKEN_PARAMS: [&str; 7] = ["grant_type", "code", "redirect_uri", "code_verifier", "refresh_token", "client_id", "client_secret"];
    if let Some(name) = repeated(&form, &TOKEN_PARAMS) {
        return Ok(oauth_error(400, "invalid_request", &format!("{name} must not be repeated.")));
    }
    let Ok((client_id, client_secret, basic)) = client_credentials(ctx, &form) else {
        return Ok(invalid_client(true));
    };
    let client = match client_id {
        Some(id) => find_client(&id).await?,
        None => None,
    };
    let Some(client) = client.filter(|client| is_client_secret(client, client_secret.as_deref())) else {
        return Ok(invalid_client(basic));
    };

    let issued = match param(&form, "grant_type").as_deref() {
        Some("authorization_code") => {
            let code = param(&form, "code").unwrap_or_default();
            let verifier = param(&form, "code_verifier").unwrap_or_default();
            grants::redeem_code(&code, &client, param(&form, "redirect_uri").as_deref(), &verifier).await?
        }
        Some("refresh_token") => grants::refresh(&param(&form, "refresh_token").unwrap_or_default(), &client).await?,
        Some(_) => return Ok(oauth_error(400, "unsupported_grant_type", "Only authorization_code and refresh_token are supported.")),
        None => return Ok(oauth_error(400, "invalid_request", "grant_type is required.")),
    };
    Ok(match issued {
        Issued::Tokens { access_token, refresh_token, expires_in, scope } => json_answer(
            &json!({
                "access_token": access_token,
                "token_type": "Bearer",
                "expires_in": expires_in,
                "refresh_token": refresh_token,
                "scope": scope,
            }),
            200,
        ),
        Issued::Refused(description) => oauth_error(400, "invalid_grant", description),
    })
}

/// What a request's bearer token proves.
pub enum Bearer {
    /// No `Authorization: Bearer` header.
    Missing,
    /// A token that is not one of ours, has expired, or whose grant ended.
    Invalid,
    /// The person the token acts for, and what it may do.
    User(UserRow, Access),
}

/// Checks the access token an MCP request carries.
pub async fn authenticate(ctx: &Ctx) -> Result<Bearer> {
    let token = ctx.header("authorization").and_then(|value| {
        let (scheme, rest) = value.split_once(' ')?;
        scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim().to_string())
    });
    let Some(token) = token else { return Ok(Bearer::Missing) };
    if token.len() > 200 {
        return Ok(Bearer::Invalid);
    }
    Ok(match grants::authenticate(&token).await? {
        Some((user, access)) => Bearer::User(user, access),
        None => Bearer::Invalid,
    })
}

/// The `WWW-Authenticate` challenge that sends a client to discovery.
pub fn bearer_challenge(invalid: bool) -> String {
    let mut challenge = format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\", scope=\"{SCOPE_READ}\"", base_url());
    if invalid {
        challenge.push_str(", error=\"invalid_token\"");
    }
    challenge
}

/// The challenge that answers a read-only token's call to a tool that
/// writes: the scope to ask for when the person connects again (RFC 6750 §3.1).
pub fn insufficient_scope_challenge() -> String {
    format!(
        "Bearer error=\"insufficient_scope\", scope=\"{}\", resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
        Access::Write.scope(),
        base_url()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const CLIENT_ID: &str = "123e4567-e89b-12d3-a456-426614174000";

    fn client(redirect_uris: &[&str]) -> Client {
        Client { id: CLIENT_ID.into(), name: "Claude".into(), redirect_uris: redirect_uris.iter().map(|uri| uri.to_string()).collect(), secret_hash: None }
    }

    fn params() -> Vec<(String, String)> {
        [
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", CALLBACK),
            ("state", "xyz"),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
            ("scope", SCOPE_READ),
        ]
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
    }

    fn with(mut params: Vec<(String, String)>, key: &str, value: Option<&str>) -> Vec<(String, String)> {
        params.retain(|(name, _)| name != key);
        if let Some(value) = value {
            params.push((key.into(), value.into()));
        }
        params
    }

    fn check(params: &Params) -> std::result::Result<Consent, Refusal> {
        check_authorize(params, Some(client(&[CALLBACK])))
    }

    fn redirect_error(result: std::result::Result<Consent, Refusal>) -> &'static str {
        match result {
            Err(Refusal::Redirect { error, .. }) => error,
            other => panic!("expected a redirect, got {other:?}"),
        }
    }

    #[test]
    fn a_complete_request_is_accepted() {
        let consent = check(&params()).unwrap();
        assert_eq!(
            consent,
            Consent {
                client_id: CLIENT_ID.into(),
                client_name: "Claude".into(),
                redirect_uri: CALLBACK.into(),
                state: Some("xyz".into()),
                code_challenge: CHALLENGE.into(),
                redirect_given: true,
                access: Access::Read,
            }
        );
    }

    #[test]
    fn an_unknown_client_or_redirect_uri_is_never_redirected_to() {
        assert!(matches!(check_authorize(&params(), None), Err(Refusal::Page(_))));
        assert!(matches!(check_authorize(&with(params(), "client_id", None), Some(client(&[CALLBACK]))), Err(Refusal::Page(_))));
        let elsewhere = with(params(), "redirect_uri", Some("https://claude.com/api/mcp/auth_callback"));
        assert!(matches!(check(&elsewhere), Err(Refusal::Page(_))));
        // A client registered with a URI the policy no longer allows.
        let stale = with(params(), "redirect_uri", Some("http://agent.example/cb"));
        assert!(matches!(check_authorize(&stale, Some(client(&["http://agent.example/cb"]))), Err(Refusal::Page(_))));
    }

    #[test]
    fn pkce_s256_is_required() {
        assert_eq!(redirect_error(check(&with(params(), "code_challenge_method", Some("plain")))), "invalid_request");
        assert_eq!(redirect_error(check(&with(params(), "code_challenge", None))), "invalid_request");
        assert_eq!(redirect_error(check(&with(params(), "code_challenge", Some("short")))), "invalid_request");
    }

    #[test]
    fn other_response_types_scopes_and_resources_are_refused() {
        assert_eq!(redirect_error(check(&with(params(), "response_type", Some("token")))), "unsupported_response_type");
        assert_eq!(redirect_error(check(&with(params(), "scope", Some("doc.read doc.admin")))), "invalid_scope");
        assert_eq!(redirect_error(check(&with(params(), "scope", Some("openid")))), "invalid_scope");
        assert_eq!(redirect_error(check(&with(params(), "resource", Some("https://elsewhere.example/mcp")))), "invalid_target");
        assert_eq!(redirect_error(check(&with(params(), "state", Some(&"s".repeat(2049))))), "invalid_request");
    }

    #[test]
    fn the_scope_asked_for_chooses_the_access_offered_first() {
        let access = |scope: Option<&str>| check(&with(params(), "scope", scope)).map(|consent| consent.access);
        assert_eq!(access(None), Ok(Access::Read));
        assert_eq!(access(Some("")), Ok(Access::Read));
        assert_eq!(access(Some("doc.read")), Ok(Access::Read));
        assert_eq!(access(Some("doc.read doc.write")), Ok(Access::Write));
        assert_eq!(access(Some("doc.write")), Ok(Access::Write));
        assert_eq!(access(Some("doc.write  doc.read")), Ok(Access::Write));
    }

    #[test]
    fn the_only_registered_redirect_uri_is_the_default() {
        let consent = check(&with(params(), "redirect_uri", None)).unwrap();
        assert_eq!((consent.redirect_uri.as_str(), consent.redirect_given), (CALLBACK, false));
        let two = check_authorize(&with(params(), "redirect_uri", None), Some(client(&[CALLBACK, "https://claude.ai/other"])));
        assert!(matches!(two, Err(Refusal::Page(_))));
    }

    #[test]
    fn redirects_keep_the_client_query() {
        assert_eq!(with_query("http://localhost:3000/cb?a=1", &[("code", "c d"), ("state", "s")]), "http://localhost:3000/cb?a=1&code=c+d&state=s");
        assert_eq!(origin_of("http://localhost:3000/cb").as_deref(), Some("http://localhost:3000"));
        assert_eq!(form_action_source("cursor://anysphere.cursor-retrieval/cb").as_deref(), Some("cursor:"));
        assert_eq!(
            content_security_policy(&[CALLBACK, "", "https://claude.ai/again"]),
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https://claude.ai; frame-ancestors 'none'; base-uri 'none'"
        );
    }

    #[test]
    fn a_client_on_an_ipv6_loopback_address_is_let_through_by_its_scheme() {
        assert_eq!(form_action_source("http://[::1]:8080/callback").as_deref(), Some("http:"));
        assert_eq!(form_action_source("http://127.0.0.1:8080/callback").as_deref(), Some("http://127.0.0.1:8080"));
        assert_eq!(form_action_source("cursor://anysphere.cursor-retrieval/oauth").as_deref(), Some("cursor:"));
    }

    #[test]
    fn only_the_connector_return_path_is_one() {
        for path in [SSO_RETURN_PATH, "/oauth/authorize/sso/", "/OAuth/Authorize/SSO", "/oauth/authorize/sso?x=1"] {
            assert!(is_connector_return_path(path), "{path}");
        }
        for path in ["/", "/oauth/authorize", "/oauth/authorize/ssox", "/x/oauth/authorize/sso"] {
            assert!(!is_connector_return_path(path), "{path}");
        }
    }

    #[test]
    fn a_repeated_parameter_is_found() {
        let twice = with(params(), "scope", Some("doc.read"));
        let mut twice = twice;
        twice.push(("scope".into(), "doc.write".into()));
        assert_eq!(repeated(&twice, &AUTHORIZE_PARAMS), Some("scope"));
        assert_eq!(repeated(&params(), &AUTHORIZE_PARAMS), None);
    }

    #[test]
    fn client_names_are_cleaned() {
        assert_eq!(clean_client_name(Some("  Claude\u{0}\n ")), "Claude");
        assert_eq!(clean_client_name(Some("   ")), DEFAULT_CLIENT_NAME);
        assert_eq!(clean_client_name(None), DEFAULT_CLIENT_NAME);
        assert_eq!(clean_client_name(Some(&"x".repeat(500))).chars().count(), MAX_CLIENT_NAME_CHARS);
    }

    #[test]
    fn registrations_are_checked() {
        let body = |value: Value| value.as_object().cloned().unwrap();
        assert_eq!(
            check_registration(&body(json!({ "redirect_uris": [CALLBACK], "client_name": "Claude" }))),
            Ok(Registration { name: "Claude".into(), redirect_uris: vec![CALLBACK.into()], auth: AUTH_METHOD_NONE })
        );
        assert_eq!(check_registration(&body(json!({ "redirect_uris": [] }))).unwrap_err().0, "invalid_redirect_uri");
        assert_eq!(check_registration(&body(json!({ "redirect_uris": ["javascript:alert(1)"] }))).unwrap_err().0, "invalid_redirect_uri");
        assert_eq!(check_registration(&body(json!({ "redirect_uris": [CALLBACK], "grant_types": ["client_credentials"] }))).unwrap_err().0, "invalid_client_metadata");
        assert_eq!(check_registration(&body(json!({ "redirect_uris": [CALLBACK], "response_types": ["token"] }))).unwrap_err().0, "invalid_client_metadata");
        assert_eq!(check_registration(&body(json!({ "redirect_uris": [CALLBACK], "token_endpoint_auth_method": "private_key_jwt" }))).unwrap_err().0, "invalid_client_metadata");
        assert_eq!(check_registration(&body(json!({ "redirect_uris": [CALLBACK], "token_endpoint_auth_method": "client_secret_basic" }))).unwrap().auth, AUTH_METHOD_BASIC);
    }
}
