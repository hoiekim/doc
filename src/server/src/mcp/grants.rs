//! What the connector keeps in the database: the clients that registered,
//! the consents waiting on a provider sign-in, and the grants.
//!
//! A grant is a row of `sessions`, with the client it was made for and the
//! hashes of its live code or tokens, so it is held to everything a browser
//! session is (`auth::session_user`): it ends with a password change or
//! reset, a sign-out everywhere, the account's deactivation, a provider event
//! that ends the person's sessions, single sign-on's re-check, or once the
//! way it signed in is turned off, and it shows among the person's sessions,
//! where they can end it. Its own token hash is of a value nobody is given,
//! so no cookie can ever find it.
//!
//! Every code and token is `<kind>.<row id>.<secret>`: the row is read by its
//! id and the secret checked against the hash it holds, so nothing secret
//! is stored and nothing is signed.

use chrono::{DateTime, Duration, Utc};
use hoie_database_client::{col, now, Delete, Insert, Query, Update, Value as DbValue};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::{hash_token, same_hash, session_user, AuthUser, ProviderSession, JOINED_USER_COLUMNS};
use crate::common::ids::{is_uuid, token};
use crate::db::{db, json as db_json, opt_text, text, texts, time, Row};
use crate::http::Result;
use crate::sso::{end_session, RECHECK_MS};

/// How long a code, and a consent waiting on its provider sign-in, can be used.
pub const CODE_LIFETIME_S: i64 = 5 * 60;
pub const ACCESS_LIFETIME_S: i64 = 60 * 60;
/// How long a grant lasts from the person's consent, refreshes included.
pub const GRANT_LIFETIME_S: i64 = 30 * 24 * 60 * 60;
/// A client is forgotten this long after it registered without ever getting tokens.
const NEW_CLIENT_LIFETIME_S: i64 = 24 * 60 * 60;
/// A client is forgotten this long after it last got tokens: past the end of every grant it holds.
const CLIENT_LIFETIME_S: i64 = GRANT_LIFETIME_S + 24 * 60 * 60;
/// A grant's last use is written at most this often.
const SEEN_EVERY_MS: i64 = 60 * 1000;

pub const KIND_CODE: &str = "code";
pub const KIND_ACCESS: &str = "access";
pub const KIND_REFRESH: &str = "refresh";
pub const KIND_CONSENT: &str = "consent";
pub const KIND_SECRET: &str = "secret";

/// How the person confirmed who they are when they allowed a grant.
pub const VIA_PASSWORD: &str = "password";
pub const VIA_SSO: &str = "sso";

/// The scope that lets a connector read the workspace.
pub const SCOPE_READ: &str = "doc.read";
/// The scope that also lets it write: create and change pages, and comment.
pub const SCOPE_WRITE: &str = "doc.write";

/// What a grant lets its connector do, as the person chose on the consent page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Search and read.
    Read,
    /// Search and read, create and change pages, and comment.
    Write,
}

impl Access {
    /// The scope a token for this access is reported with.
    pub fn scope(self) -> &'static str {
        match self {
            Access::Read => SCOPE_READ,
            Access::Write => "doc.read doc.write",
        }
    }

    /// How a grant's row, and the consent form, name it.
    pub fn name(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
        }
    }

    pub fn from_name(name: &str) -> Option<Access> {
        match name {
            "read" => Some(Access::Read),
            "write" => Some(Access::Write),
            _ => None,
        }
    }

    /// What a grant's row records. Grants made before connectors could
    /// write record nothing, and read.
    pub fn of_connector(connector: &Value) -> Option<Access> {
        match connector.get("access") {
            None | Some(Value::Null) => Some(Access::Read),
            Some(value) => Access::from_name(value.as_str()?),
        }
    }
}

/// A registered client.
#[derive(Debug, Clone, PartialEq)]
pub struct Client {
    pub id: String,
    pub name: String,
    pub redirect_uris: Vec<String>,
    /// Set for a confidential client.
    pub secret_hash: Option<String>,
}

/// What an authorization request asked, once checked: what a code is bound to.
#[derive(Debug, Clone, PartialEq)]
pub struct Consent {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub code_challenge: String,
    /// The request named its redirect URI, rather than leaving the client's only one.
    pub redirect_given: bool,
    /// What the request asked for, until the person chooses on the consent page.
    pub access: Access,
}

impl Consent {
    fn to_json(&self) -> Value {
        json!({
            "client": self.client_name,
            "redirectUri": self.redirect_uri,
            "state": self.state,
            "challenge": self.code_challenge,
            "redirectGiven": self.redirect_given,
            "access": self.access.name(),
        })
    }

    fn from_json(client_id: String, value: &Value) -> Option<Consent> {
        Some(Consent {
            client_id,
            client_name: value.get("client")?.as_str()?.to_string(),
            redirect_uri: value.get("redirectUri")?.as_str()?.to_string(),
            state: value.get("state").and_then(Value::as_str).map(str::to_string),
            code_challenge: value.get("challenge")?.as_str()?.to_string(),
            redirect_given: value.get("redirectGiven")?.as_bool()?,
            access: Access::of_connector(value)?,
        })
    }
}

/// `<kind>.<id>.<secret>`.
fn compose(kind: &str, id: &str, secret: &str) -> String {
    format!("{kind}.{id}.{secret}")
}

/// The row id and secret of a value of this kind, or `None` for anything else.
pub fn parse(kind: &str, value: &str) -> Option<(String, String)> {
    let mut parts = value.splitn(3, '.');
    let (given_kind, id, secret) = (parts.next()?, parts.next()?, parts.next()?);
    let well_formed = secret.len() == 43 && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (given_kind == kind && is_uuid(id) && well_formed).then(|| (id.to_ascii_lowercase(), secret.to_string()))
}

/// `BASE64URL(SHA256(verifier))`, the S256 challenge of a PKCE verifier.
pub fn s256_challenge(verifier: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Whether a PKCE verifier, or a challenge, is well formed (RFC 7636 §4.1):
/// 43 to 128 of the unreserved characters.
pub fn is_valid_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len()) && verifier.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn at(seconds_from_now: i64) -> DateTime<Utc> {
    Utc::now() + Duration::seconds(seconds_from_now)
}

// ---------------------------------------------------------------------------
// Clients

/// Registers a client; for a confidential one, also returns its secret.
pub async fn register_client(name: &str, redirect_uris: &[String], confidential: bool) -> Result<(String, Option<String>)> {
    let secret = confidential.then(token);
    let row = db()
        .insert(
            Insert::into("oauth_clients")
                .set("name", text(name))
                .set("redirect_uris", texts(redirect_uris))
                .set("secret_hash", opt_text(secret.as_deref().map(hash_token).as_deref()))
                .set("expires_at", time(at(NEW_CLIENT_LIFETIME_S)))
                .returning(["id"]),
        )
        .await?
        .first();
    let id = row.map(|row| row.str("id")).unwrap_or_default();
    Ok((id.clone(), secret.map(|secret| compose(KIND_SECRET, &id, &secret))))
}

/// A registered client that is not yet forgotten.
pub async fn find_client(id: &str) -> Result<Option<Client>> {
    if !is_uuid(id) {
        return Ok(None);
    }
    let row = db()
        .first(
            Query::table("oauth_clients")
                .key([id.to_ascii_lowercase()])
                .filter(col("expires_at").gt(now()))
                .columns(["id", "name", "redirect_uris", "secret_hash"]),
        )
        .await?;
    Ok(row.map(|row| Client { id: row.str("id"), name: row.str("name"), redirect_uris: row.strings("redirect_uris"), secret_hash: row.opt_str("secret_hash") }))
}

/// Whether `secret` is the client's own. A public client has none to check.
pub fn is_client_secret(client: &Client, secret: Option<&str>) -> bool {
    let Some(stored) = &client.secret_hash else { return true };
    let Some((id, value)) = secret.and_then(|secret| parse(KIND_SECRET, secret)) else { return false };
    id == client.id && same_hash(&hash_token(&value), stored)
}

/// Keeps a client that just got tokens for as long as they can be refreshed.
async fn keep_client(client_id: &str) -> Result<()> {
    db().update(Update::table("oauth_clients").key([client_id]).set("expires_at", time(at(CLIENT_LIFETIME_S)))).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Consents waiting on a provider sign-in

/// Keeps a consent until the provider sign-in started for it comes back to
/// the callback; returns the value of the cookie that carries it there.
pub async fn hold_consent(consent: &Consent, login_state: &str) -> Result<String> {
    let secret = token();
    let row = db()
        .insert(
            Insert::into("oauth_consents")
                .set("client_id", consent.client_id.as_str())
                .set("secret_hash", hash_token(&secret))
                .set("login_state", text(login_state))
                .set("request", db_json(&consent.to_json()))
                .set("expires_at", time(at(CODE_LIFETIME_S)))
                .returning(["id"]),
        )
        .await?
        .first();
    Ok(compose(KIND_CONSENT, &row.map(|row| row.str("id")).unwrap_or_default(), &secret))
}

/// The consent this browser holds for the provider sign-in that came back
/// with `login_state`, taken so it is finished once.
pub async fn take_consent(cookie: &str, login_state: &str) -> Result<Option<Consent>> {
    let Some((id, secret)) = parse(KIND_CONSENT, cookie) else { return Ok(None) };
    let row = db()
        .delete(
            Delete::from("oauth_consents")
                .key([id.as_str()])
                .filter(col("secret_hash").eq(hash_token(&secret)))
                .filter(col("login_state").eq(text(login_state)))
                .filter(col("expires_at").gt(now()))
                .returning(["client_id", "request"]),
        )
        .await?
        .first();
    Ok(row.and_then(|row| Consent::from_json(row.str("client_id"), &row.json("request"))))
}

// ---------------------------------------------------------------------------
// Grants

/// Where a grant's consent came from, as its row records it.
pub struct Origin<'a> {
    pub user_agent: Option<&'a str>,
    pub ip: &'a str,
}

/// Records a person's consent as a grant, and returns its code. A grant
/// through single sign-on keeps the provider's session it signed in with,
/// re-checked as a browser session's is.
pub async fn start_grant(user_id: &str, consent: &Consent, provider: Option<ProviderSession>, origin: &Origin<'_>) -> Result<String> {
    let secret = token();
    let (sid, refresh_token) = match &provider {
        Some(provider) => (Some(provider.sid.clone()), provider.refresh_token.clone()),
        None => (None, None),
    };
    let recheck_at = provider.as_ref().map(|_| time(Utc::now() + Duration::milliseconds(RECHECK_MS)));
    let mut connector = consent.to_json();
    connector["via"] = Value::from(if provider.is_some() { VIA_SSO } else { VIA_PASSWORD });
    let row = db()
        .insert(
            Insert::into("sessions")
                .set("user_id", user_id)
                // The grant is never found by its token hash: nobody is given the value.
                .set("token_hash", hash_token(&token()))
                .set("user_agent", opt_text(origin.user_agent.filter(|ua| !ua.is_empty())))
                .set("ip", opt_text(Some(origin.ip).filter(|ip| !ip.is_empty())))
                .set("expires_at", time(at(CODE_LIFETIME_S)))
                .set("auth_sid", opt_text(sid.as_deref()))
                .set("auth_refresh_token", opt_text(refresh_token.as_deref()))
                .set("auth_recheck_at", recheck_at.unwrap_or(DbValue::Null))
                .set("client_id", consent.client_id.as_str())
                .set("connector", db_json(&connector))
                .set("code_hash", hash_token(&secret))
                .returning(["id"]),
        )
        .await?
        .first();
    Ok(compose(KIND_CODE, &row.map(|row| row.str("id")).unwrap_or_default(), &secret))
}

/// A grant's row with its person, read by id, while it has not expired.
async fn grant_row(id: &str, client_id: Option<&str>) -> Result<Option<Row>> {
    let mut query = Query::table("sessions")
        .alias("s")
        .key([id])
        .join(Query::table("users").alias("u").key([col("s.user_id")]).filter(col("u.deactivated_at").is_null()))
        .filter(col("s.expires_at").gt(now()))
        .filter(col("s.client_id").is_not_null())
        .select("session_id", col("s.id"))
        .select("session_created_at", col("s.created_at"))
        .select("session_last_seen_at", col("s.last_seen_at"))
        .select("session_auth_refresh_token", col("s.auth_refresh_token"))
        .select("session_auth_recheck_at", col("s.auth_recheck_at"))
        .select("session_client_id", col("s.client_id"))
        .select("session_connector", col("s.connector"))
        .select("session_code_hash", col("s.code_hash"))
        .select("session_access_hash", col("s.access_hash"))
        .select("session_access_expires_at", col("s.access_expires_at"))
        .select("session_refresh_hash", col("s.refresh_hash"))
        .select("session_previous_refresh_hash", col("s.previous_refresh_hash"))
        .columns(JOINED_USER_COLUMNS);
    if let Some(client_id) = client_id {
        query = query.filter(col("s.client_id").eq(client_id));
    }
    Ok(db().first(query).await?)
}

/// What a token request gets.
#[derive(Debug)]
pub enum Issued {
    Tokens { access_token: String, refresh_token: String, expires_in: i64, scope: &'static str },
    /// `invalid_grant`, with why.
    Refused(&'static str),
}

/// When a grant consented to at `created_ms` ends, and when an access token
/// issued `now_ms` expires: an hour later, or at that end if it comes first.
pub fn deadlines(created_ms: i64, now_ms: i64) -> (i64, i64) {
    let end = created_ms + GRANT_LIFETIME_S * 1000;
    (end, (now_ms + ACCESS_LIFETIME_S * 1000).min(end))
}

fn utc(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ms).unwrap_or_else(Utc::now)
}

/// New access and refresh tokens for a grant, set only while `current`
/// (the column holding the code or refresh token being spent) still holds
/// `spent`: of two requests spending the same one, one gets tokens.
async fn issue(row: &Row, current: &str, spent: &str) -> Result<Issued> {
    let id = row.str("session_id");
    let Some(granted) = Access::of_connector(&row.json("session_connector")) else {
        return Ok(Issued::Refused("The connection is not valid."));
    };
    let now_ms = Utc::now().timestamp_millis();
    let (end, access_expires) = deadlines(row.opt_millis("session_created_at").unwrap_or(now_ms), now_ms);
    let (access, refresh) = (token(), token());
    // Before the tokens change, so a failure here leaves the client holding
    // tokens that still work rather than ones it never received.
    keep_client(&row.str("session_client_id")).await?;
    // The refresh token being replaced is kept so that it, and only it, ends
    // the grant if it comes back (`refresh`).
    let previous_refresh = if current == "refresh_hash" { text(spent) } else { DbValue::Null };
    let written = db()
        .update(
            Update::table("sessions")
                .key([id.as_str()])
                .filter(col(current).eq(spent))
                .set("code_hash", DbValue::Null)
                .set("access_hash", hash_token(&access))
                .set("access_expires_at", time(utc(access_expires)))
                .set("refresh_hash", hash_token(&refresh))
                .set("previous_refresh_hash", previous_refresh)
                .set("expires_at", time(utc(end)))
                .set("last_seen_at", now()),
        )
        .await?;
    if written.affected == 0 {
        return Ok(Issued::Refused(if current == "code_hash" { "The code has already been used." } else { "The refresh token has already been used." }));
    }
    Ok(Issued::Tokens {
        access_token: compose(KIND_ACCESS, &id, &access),
        refresh_token: compose(KIND_REFRESH, &id, &refresh),
        expires_in: (access_expires - now_ms) / 1000,
        scope: granted.scope(),
    })
}

/// `grant_type=authorization_code`: a code for the client it was issued to,
/// presented with the redirect URI and PKCE verifier its request named.
pub async fn redeem_code(code: &str, client: &Client, redirect_uri: Option<&str>, verifier: &str) -> Result<Issued> {
    let invalid = "The code is not valid or has expired.";
    let Some((id, secret)) = parse(KIND_CODE, code) else { return Ok(Issued::Refused(invalid)) };
    let Some(row) = grant_row(&id, Some(&client.id)).await? else { return Ok(Issued::Refused(invalid)) };
    let spent = hash_token(&secret);
    if !row.opt_str("session_code_hash").is_some_and(|stored| same_hash(&stored, &spent)) {
        return Ok(Issued::Refused(invalid));
    }
    let Some(consent) = Consent::from_json(client.id.clone(), &row.json("session_connector")) else { return Ok(Issued::Refused(invalid)) };
    match redirect_uri {
        Some(uri) if uri != consent.redirect_uri => return Ok(Issued::Refused("redirect_uri does not match the authorization request.")),
        None if consent.redirect_given => return Ok(Issued::Refused("redirect_uri is required: the authorization request named one.")),
        _ => {}
    }
    if !is_valid_verifier(verifier) || !same_hash(&s256_challenge(verifier), &consent.code_challenge) {
        return Ok(Issued::Refused("The PKCE code verifier does not match."));
    }
    if session_user(&row).await?.is_none() {
        return Ok(Issued::Refused("The account is no longer available."));
    }
    issue(&row, "code_hash", &spent).await
}

/// `grant_type=refresh_token`. Refresh tokens rotate: each is good once, and
/// the one last replaced, presented again (stolen, or replayed), ends the
/// grant (OAuth 2.1 §4.3.1). Any other value is only refused: the grant's id
/// is no secret, so a made-up token must not be able to end it.
pub async fn refresh(refresh_token: &str, client: &Client) -> Result<Issued> {
    let invalid = "The refresh token is not valid or has expired.";
    let Some((id, secret)) = parse(KIND_REFRESH, refresh_token) else { return Ok(Issued::Refused(invalid)) };
    let Some(row) = grant_row(&id, Some(&client.id)).await? else { return Ok(Issued::Refused(invalid)) };
    let Some(stored) = row.opt_str("session_refresh_hash") else { return Ok(Issued::Refused(invalid)) };
    let spent = hash_token(&secret);
    if !same_hash(&stored, &spent) {
        if row.opt_str("session_previous_refresh_hash").is_some_and(|previous| same_hash(&previous, &spent)) {
            end_session(&id).await?;
            return Ok(Issued::Refused("The refresh token has already been used: the connection has ended."));
        }
        return Ok(Issued::Refused(invalid));
    }
    if session_user(&row).await?.is_none() {
        return Ok(Issued::Refused("The connection has ended."));
    }
    issue(&row, "refresh_hash", &spent).await
}

/// The person an access token acts for, and what it may do, while its grant holds.
pub async fn authenticate(access_token: &str) -> Result<Option<(AuthUser, Access)>> {
    let Some((id, secret)) = parse(KIND_ACCESS, access_token) else { return Ok(None) };
    let Some(row) = grant_row(&id, None).await? else { return Ok(None) };
    let now_ms = Utc::now().timestamp_millis();
    let fresh = row.opt_millis("session_access_expires_at").is_some_and(|expires| expires > now_ms);
    let matches = row.opt_str("session_access_hash").is_some_and(|stored| same_hash(&stored, &hash_token(&secret)));
    if !fresh || !matches {
        return Ok(None);
    }
    let Some(access) = Access::of_connector(&row.json("session_connector")) else { return Ok(None) };
    let Some(user) = session_user(&row).await? else { return Ok(None) };
    if now_ms - row.opt_millis("session_last_seen_at").unwrap_or(0) > SEEN_EVERY_MS {
        db().update(Update::table("sessions").key([id.as_str()]).set("last_seen_at", now())).await?;
    }
    Ok(Some((user, access)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "123e4567-e89b-12d3-a456-426614174000";

    #[test]
    fn values_name_their_kind_row_and_secret() {
        let secret = token();
        let code = compose(KIND_CODE, ID, &secret);
        assert_eq!(parse(KIND_CODE, &code), Some((ID.to_string(), secret.clone())));
        assert_eq!(parse(KIND_ACCESS, &code), None);
        assert_eq!(parse(KIND_CODE, &compose(KIND_CODE, &ID.to_uppercase(), &secret)), Some((ID.to_string(), secret.clone())));
        for bad in [
            String::new(),
            "code".into(),
            format!("code.{ID}"),
            format!("code.not-a-uuid.{secret}"),
            format!("code.{ID}.short"),
            format!("code.{ID}.{secret}x"),
            format!("code.{ID}.{}", "+".repeat(43)),
        ] {
            assert_eq!(parse(KIND_CODE, &bad), None, "{bad}");
        }
    }

    #[test]
    fn pkce_verifiers_are_checked() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(s256_challenge(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert!(is_valid_verifier(verifier));
        assert!(!is_valid_verifier("short"));
        assert!(!is_valid_verifier(&"a".repeat(129)));
        assert!(!is_valid_verifier(&format!("{}+", "a".repeat(43))));
    }

    #[test]
    fn a_grant_ends_a_fixed_time_after_consent_however_often_it_is_refreshed() {
        let consented = 1_000_000_000;
        let span = GRANT_LIFETIME_S * 1000;
        assert_eq!(deadlines(consented, consented), (consented + span, consented + ACCESS_LIFETIME_S * 1000));
        let late = consented + span - 60_000;
        assert_eq!(deadlines(consented, late), (consented + span, consented + span));
    }

    #[test]
    fn a_consent_survives_its_row() {
        let consent = Consent {
            client_id: ID.into(),
            client_name: "Claude".into(),
            redirect_uri: "https://claude.ai/api/mcp/auth_callback".into(),
            state: None,
            code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
            redirect_given: true,
            access: Access::Write,
        };
        assert_eq!(Consent::from_json(ID.into(), &consent.to_json()), Some(consent.clone()));
        assert_eq!(Consent::from_json(ID.into(), &json!({})), None);
        // A consent kept before connectors could write reads.
        let mut older = consent.to_json();
        older.as_object_mut().unwrap().remove("access");
        assert_eq!(Consent::from_json(ID.into(), &older).map(|consent| consent.access), Some(Access::Read));
        let mut unknown = consent.to_json();
        unknown["access"] = json!("admin");
        assert_eq!(Consent::from_json(ID.into(), &unknown), None);
    }

    #[test]
    fn access_names_its_scope() {
        assert_eq!((Access::Read.scope(), Access::Write.scope()), ("doc.read", "doc.read doc.write"));
        for access in [Access::Read, Access::Write] {
            assert_eq!(Access::from_name(access.name()), Some(access));
            assert_eq!(Access::of_connector(&json!({ "access": access.name() })), Some(access));
        }
        assert_eq!(Access::of_connector(&json!({ "client": "Claude" })), Some(Access::Read));
        assert_eq!(Access::of_connector(&json!({ "access": 1 })), None);
    }
}
