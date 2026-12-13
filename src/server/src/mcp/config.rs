//! Where the connector is served, and where it may send a browser back to.

use crate::config::config;

/// The longest redirect URI a client may register.
pub const MAX_REDIRECT_URI_LENGTH: usize = 2000;

/// The app's origin (`APP_URL`), without a trailing slash: the OAuth issuer,
/// and where every URL the discovery documents name starts.
pub fn base_url() -> String {
    config().app_url.clone()
}

/// The protected resource: the MCP endpoint, which access tokens are for.
pub fn resource() -> String {
    format!("{}/mcp", base_url())
}

/// Schemes no client may receive a code through: they run script, read
/// local files, or are not an app's to claim.
const REFUSED_SCHEMES: [&str; 15] = [
    "javascript", "data", "vbscript", "file", "blob", "about", "filesystem", "view-source", "ftp", "ws", "wss", "mailto", "tel",
    "sms", "intent",
];

/// Whether a client may register `uri` to receive authorization codes. Any
/// MCP client may connect, so by default that is:
///
/// - an `https` URI: a web client's callback;
/// - an `http` URI on a loopback address, any port: a client on the user's
///   own machine (RFC 8252 §7.3), which may then ask with another port
///   ([`is_registered_redirect_uri`]);
/// - a URI in an app's own scheme, such as `cursor://…`: a desktop client
///   (RFC 8252 §7.1), unless the scheme is one of [`REFUSED_SCHEMES`].
///
/// Registration is open, so what keeps a code from reaching someone the user
/// did not mean to connect is the consent page, which names where the code
/// goes, and PKCE. `MCP_REDIRECT_URIS` narrows the list to exact URIs (with
/// loopback ones still allowed) for a server that should serve known
/// clients only.
pub fn is_allowed_redirect_uri(uri: &str) -> bool {
    is_allowed_redirect_uri_with(uri, &config().mcp_redirect_uris)
}

pub fn is_allowed_redirect_uri_with(uri: &str, configured: &[String]) -> bool {
    if uri.is_empty() || uri.len() > MAX_REDIRECT_URI_LENGTH {
        return false;
    }
    let Ok(parsed) = url::Url::parse(uri) else { return false };
    // No fragment (RFC 6749 §3.1.2), and nothing that can hide where it goes.
    if parsed.fragment().is_some() || !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if is_loopback(&parsed) && uri.starts_with("http://") {
        return true;
    }
    if !configured.is_empty() {
        return configured.iter().any(|allowed| allowed == uri);
    }
    match parsed.scheme() {
        "https" => parsed.host_str().is_some_and(|host| !host.is_empty()) && uri.starts_with("https://"),
        "http" => false,
        scheme => !REFUSED_SCHEMES.contains(&scheme) && uri.starts_with(&format!("{scheme}:")),
    }
}

/// Whether `uri`, named by an authorization request, is one of the client's
/// `registered` redirect URIs. A loopback one matches whatever its port: a
/// client on the user's machine takes a free port each time it asks, so the
/// port it registered need not be the one it asks with (RFC 8252 §7.3).
pub fn is_registered_redirect_uri(registered: &[String], uri: &str) -> bool {
    if registered.iter().any(|known| known == uri) {
        return true;
    }
    let Some(asked) = without_loopback_port(uri) else { return false };
    registered.iter().any(|known| without_loopback_port(known).as_deref() == Some(asked.as_str()))
}

/// A loopback `http` URI with its port taken out; `None` for any other URI.
fn without_loopback_port(uri: &str) -> Option<String> {
    let mut parsed = url::Url::parse(uri).ok()?;
    if !is_loopback(&parsed) || !uri.starts_with("http://") {
        return None;
    }
    parsed.set_port(None).ok()?;
    Some(parsed.to_string())
}

fn is_loopback(parsed: &url::Url) -> bool {
    parsed.scheme() == "http"
        && matches!(
            parsed.host(),
            Some(url::Host::Domain("localhost")) | Some(url::Host::Ipv4(std::net::Ipv4Addr::LOCALHOST)) | Some(url::Host::Ipv6(std::net::Ipv6Addr::LOCALHOST))
        )
}

/// Where a redirect URI sends the browser, as the consent page names it:
/// the host of a web callback, or the app scheme of a desktop one.
pub fn redirect_destination(uri: &str) -> String {
    let Ok(parsed) = url::Url::parse(uri) else { return uri.to_string() };
    match (parsed.scheme(), parsed.host_str()) {
        ("https", Some(host)) => host.to_string(),
        ("http", Some(host)) => {
            let place = match parsed.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            };
            // Only a loopback address is this computer; another `http` host is
            // one `MCP_REDIRECT_URIS` let in.
            if is_loopback(&parsed) {
                format!("{place} on this computer")
            } else {
                place
            }
        }
        (scheme, Some(host)) if !host.is_empty() => format!("the app that opens {scheme}:// links ({scheme}://{host})"),
        (scheme, _) => format!("the app that opens {scheme}: links"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_web_loopback_or_app_callback_is_allowed() {
        for uri in [
            "https://claude.ai/api/mcp/auth_callback",
            "https://chatgpt.com/connector_platform_oauth_redirect",
            "https://agent.example/oauth/callback?x=1",
            "http://localhost:33418/callback",
            "http://127.0.0.1:8080/",
            "http://[::1]:9000/cb?x=1",
            "http://localhost/callback",
            "cursor://anysphere.cursor-retrieval/oauth/user-doc/callback",
            "com.example.agent:/oauth2redirect",
        ] {
            assert!(is_allowed_redirect_uri_with(uri, &[]), "{uri}");
        }
    }

    #[test]
    fn other_callbacks_are_refused() {
        for uri in [
            "",
            "not a uri",
            "https://user@agent.example/cb",
            "https://agent.example:pw@evil.example/cb",
            "https://agent.example/cb#frag",
            "http://agent.example/cb",
            "http://localhost.evil.example/callback",
            "http://localhost:80@evil.example/",
            "http://user@localhost/cb",
            "http://localhost/cb#frag",
            "http://10.0.0.1/cb",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "vbscript:msgbox",
            "ws://localhost/cb",
            "mailto:someone@example.com",
        ] {
            assert!(!is_allowed_redirect_uri_with(uri, &[]), "{uri}");
        }
        assert!(!is_allowed_redirect_uri_with(&format!("https://agent.example/{}", "a".repeat(2000)), &[]));
    }

    #[test]
    fn a_loopback_redirect_uri_matches_its_registration_on_any_port() {
        let registered = ["http://127.0.0.1/callback".to_string(), "http://[::1]:3000/cb".to_string(), "https://agent.example/cb".to_string()];
        for uri in ["http://127.0.0.1/callback", "http://127.0.0.1:51234/callback", "http://[::1]/cb", "http://[::1]:4000/cb", "https://agent.example/cb"] {
            assert!(is_registered_redirect_uri(&registered, uri), "{uri}");
        }
        for uri in [
            "http://127.0.0.1:51234/other",
            "http://127.0.0.1:51234/callback?x=1",
            "http://localhost:51234/callback",
            "https://127.0.0.1:51234/callback",
            "https://agent.example:8443/cb",
            "http://agent.example/cb",
        ] {
            assert!(!is_registered_redirect_uri(&registered, uri), "{uri}");
        }
    }

    #[test]
    fn a_configured_list_is_the_only_one_besides_loopback() {
        let configured = vec!["https://client.example/cb".to_string()];
        assert!(is_allowed_redirect_uri_with("https://client.example/cb", &configured));
        assert!(!is_allowed_redirect_uri_with("https://client.example/cb2", &configured));
        assert!(!is_allowed_redirect_uri_with("https://claude.ai/api/mcp/auth_callback", &configured));
        assert!(!is_allowed_redirect_uri_with("cursor://anysphere.cursor-retrieval/cb", &configured));
        assert!(is_allowed_redirect_uri_with("http://127.0.0.1:8080/cb", &configured));
    }

    #[test]
    fn the_consent_page_names_where_the_code_goes() {
        assert_eq!(redirect_destination("https://claude.ai/api/mcp/auth_callback"), "claude.ai");
        assert_eq!(redirect_destination("http://127.0.0.1:8080/cb"), "127.0.0.1:8080 on this computer");
        assert_eq!(redirect_destination("http://localhost/cb"), "localhost on this computer");
        assert_eq!(redirect_destination("http://agent.internal:8080/cb"), "agent.internal:8080");
        assert_eq!(
            redirect_destination("cursor://anysphere.cursor-retrieval/cb"),
            "the app that opens cursor:// links (cursor://anysphere.cursor-retrieval)"
        );
        assert_eq!(redirect_destination("com.example.agent:/cb"), "the app that opens com.example.agent: links");
    }
}
