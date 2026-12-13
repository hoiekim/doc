//! The consent page a person sees when a connector asks to use their
//! workspace, where they choose whether it reads or also edits, and the page
//! for a request that cannot go back to its client.
//!
//! Plain HTML with no script. Every value written into it is escaped.

use super::grants::Access;
use crate::jsutil::escape_html as escape;

/// What the page shows and what its form posts back.
pub struct ConsentPage<'a> {
    /// The authorization request's parameters, carried as hidden fields.
    pub params: &'a [(&'a str, String)],
    pub client_name: &'a str,
    /// Where the browser goes back to with the code (`config::redirect_destination`).
    pub redirect_host: &'a str,
    /// The account this browser is signed in to with a password, which Allow uses when the fields are left empty.
    pub signed_in_as: Option<&'a str>,
    /// Ask for an email and password (password sign-in is on).
    pub password_form: bool,
    /// Allow goes through a sign-in at the identity provider unless the
    /// password form is filled in: single sign-on is on.
    pub sso: bool,
    /// The choice selected: what the request asked for, or after a failed
    /// attempt, what the person chose.
    pub access: Access,
    /// Why the last attempt failed.
    pub error: Option<&'a str>,
}

/// The app's palette (`src/client/styles/base.css`): light, or dark when the
/// system prefers it. The page cannot see a theme picked in the app itself.
const STYLE: &str = ":root{color-scheme:light;--bg:#fff;--panel:#f8f8f7;--border:#e6e6e3;--text:#2f2e2b;--muted:#6b6a66;\
--accent:#2b6cde;--danger:#d4352b}\
@media (prefers-color-scheme:dark){:root{color-scheme:dark;--bg:#191919;--panel:#202020;--border:#2f2f2f;--text:#e6e6e4;\
--muted:#a5a5a1;--accent:#4d8ef0;--danger:#f06a62}}\
body{font-family:-apple-system,BlinkMacSystemFont,\"Segoe UI\",Roboto,Helvetica,Arial,sans-serif;background:var(--bg);\
color:var(--text);margin:0;display:flex;min-height:100vh;align-items:center;justify-content:center;padding:16px;box-sizing:border-box}\
main{background:var(--panel);border:1px solid var(--border);border-radius:10px;padding:24px;max-width:420px;width:100%;\
box-sizing:border-box}h1{font-size:20px;margin:0 0 16px}p{line-height:1.5}.error{color:var(--danger)}\
label{display:block;margin:12px 0 4px;font-size:14px}input[type=email],input[type=password]{width:100%;box-sizing:border-box;\
padding:8px;border:1px solid var(--border);border-radius:6px;font-size:16px;background:var(--bg);color:var(--text)}\
.actions{display:flex;flex-direction:row-reverse;gap:8px;margin-top:20px}button{flex:1;padding:10px;border-radius:6px;\
border:1px solid var(--border);font-size:16px;cursor:pointer;background:var(--bg);color:var(--text)}\
button[value=allow]{background:var(--accent);color:#fff;border-color:var(--accent)}.muted{color:var(--muted);font-size:14px}\
fieldset{border:0;padding:0;margin:16px 0}legend{font-weight:600;padding:0;margin-bottom:4px}\
label.choice{display:flex;gap:8px;align-items:flex-start;margin:10px 0;font-size:15px;line-height:1.4}\
label.choice input{margin-top:3px}";

fn document(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width,initial-scale=1\"><title>{}</title><style>{STYLE}</style></head><body><main>{body}</main></body></html>",
        escape(title)
    )
}

pub fn render_consent(page: &ConsentPage) -> String {
    let mut body = String::new();
    body.push_str(&format!("<h1>Allow {} to use your pages?</h1>", escape(page.client_name)));
    body.push_str("<p>It will act as you, on the spaces, pages, bases and comments you can open.</p>");
    // Any app can register and call itself anything; where the access goes
    // is what the person can check.
    body.push_str(&format!(
        "<p>Access goes to <strong>{}</strong>. Allow only if you started connecting from there: an app can give \
         itself any name.</p>",
        escape(page.redirect_host)
    ));
    if let Some(error) = page.error {
        body.push_str(&format!("<p class=\"error\" role=\"alert\">{}</p>", escape(error)));
    }
    body.push_str("<form method=\"post\" action=\"/oauth/authorize\">");
    for (name, value) in page.params {
        body.push_str(&format!("<input type=\"hidden\" name=\"{}\" value=\"{}\">", escape(name), escape(value)));
    }
    body.push_str("<fieldset><legend>What it can do</legend>");
    for (access, title, detail) in [
        (Access::Read, "Read", "Search and read. It cannot create, change or delete anything."),
        (
            Access::Write,
            "Read and edit",
            "Also create pages, change their title and text, and add and resolve comments. It cannot delete or move anything.",
        ),
    ] {
        body.push_str(&format!(
            "<label class=\"choice\"><input type=\"radio\" name=\"access\" value=\"{}\"{}><span><strong>{title}</strong><br>\
             <span class=\"muted\">{detail}</span></span></label>",
            access.name(),
            if access == page.access { " checked" } else { "" },
        ));
    }
    body.push_str("</fieldset>");
    match page.signed_in_as {
        Some(email) => body.push_str(&format!("<p>Signed in as <strong>{}</strong>.</p>", escape(email))),
        None if page.password_form => {
            body.push_str(if page.sso {
                "<p class=\"muted\">Sign in to the account to connect, or leave these empty to sign in with single sign-on.</p>"
            } else {
                "<p class=\"muted\">Sign in to the account to connect.</p>"
            });
            body.push_str(
                "<label for=\"email\">Email</label>\
                 <input type=\"email\" id=\"email\" name=\"email\" autocomplete=\"username\" autocapitalize=\"none\">\
                 <label for=\"password\">Password</label>\
                 <input type=\"password\" id=\"password\" name=\"password\" autocomplete=\"current-password\">",
            );
        }
        None => {}
    }
    if page.sso && !page.password_form {
        body.push_str("<p class=\"muted\">Allow asks you to sign in with single sign-on, to confirm the account this connection is for.</p>");
    }
    // Allow comes first, so pressing Enter in a field allows (the first submit
    // button is the form's default); the row is laid out reversed to show
    // Cancel on the left.
    body.push_str(
        "<div class=\"actions\"><button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button>\
         <button type=\"submit\" name=\"decision\" value=\"deny\">Cancel</button></div></form>",
    );
    document("Connect to Doc", &body)
}

/// A page for a request that cannot be sent back to its client.
pub fn render_error(message: &str) -> String {
    document("Cannot connect", &format!("<h1>This connection request is not valid</h1><p class=\"error\">{}</p>", escape(message)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(signed_in_as: Option<&str>, password_form: bool, sso: bool) -> String {
        render_consent(&ConsentPage { params: &[], client_name: "Claude", redirect_host: "claude.ai", signed_in_as, password_form, sso, access: Access::Read, error: None })
    }

    #[test]
    fn values_are_escaped() {
        let params = [("state", "\"><script>alert(1)</script>".to_string())];
        let html = render_consent(&ConsentPage {
            params: &params,
            client_name: "<b>Claude</b>",
            redirect_host: "claude.ai",
            signed_in_as: Some("a&b@example.com"),
            password_form: true,
            sso: false,
            access: Access::Read,
            error: Some("<i>bad</i>"),
        });
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<b>Claude"));
        assert!(!html.contains("<i>bad"));
        assert!(html.contains("&quot;&gt;&lt;script&gt;"));
        assert!(html.contains("a&amp;b@example.com"));
        assert!(!html.contains("type=\"password\""));
    }

    #[test]
    fn the_access_asked_for_is_chosen_and_the_other_offered() {
        for (access, checked, other) in [(Access::Read, "read", "write"), (Access::Write, "write", "read")] {
            let html = render_consent(&ConsentPage {
                params: &[],
                client_name: "Claude",
                redirect_host: "claude.ai",
                signed_in_as: None,
                password_form: true,
                sso: false,
                access,
                error: None,
            });
            assert!(html.contains(&format!("name=\"access\" value=\"{checked}\" checked>")), "{html}");
            assert!(html.contains(&format!("name=\"access\" value=\"{other}\">")), "{html}");
            assert_eq!(html.matches(" checked").count(), 1);
        }
    }

    #[test]
    fn allow_is_the_default_button() {
        let html = page(None, true, false);
        let first_submit = html.find("type=\"submit\"").unwrap();
        assert!(html[first_submit..].starts_with("type=\"submit\" name=\"decision\" value=\"allow\""));
    }

    #[test]
    fn the_password_form_shows_only_when_needed() {
        assert!(page(None, true, false).contains("type=\"password\""));
        assert!(page(None, true, true).contains("type=\"password\""));
        assert!(!page(None, false, true).contains("type=\"password\""));
        assert!(!page(Some("alice@example.com"), true, false).contains("type=\"password\""));
    }

    #[test]
    fn the_page_says_when_allow_goes_through_single_sign_on() {
        let through_sso = "Allow asks you to sign in with single sign-on";
        assert!(page(None, false, true).contains(through_sso));
        assert!(!page(None, true, true).contains(through_sso));
        assert!(page(None, true, true).contains("leave these empty to sign in with single sign-on"));
        assert!(!page(None, true, false).contains("single sign-on"));
        assert!(!page(Some("alice@example.com"), true, false).contains("single sign-on"));
    }
}
