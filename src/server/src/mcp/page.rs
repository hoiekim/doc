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
.primary{background:var(--accent);color:#fff;border-color:var(--accent)}.muted{color:var(--muted);font-size:14px}\
fieldset{border:0;padding:0;margin:16px 0}legend{font-weight:600;padding:0;margin-bottom:4px}\
label.choice{display:flex;gap:8px;align-items:flex-start;margin:10px 0;font-size:15px;line-height:1.4}\
label.choice input{margin-top:3px}\
form>button.sso{display:block;width:100%;margin-top:4px}\
.divider{display:flex;align-items:center;gap:10px;margin-top:16px;color:var(--muted);font-size:13px}\
.divider::before,.divider::after{content:\"\";flex:1;border-top:1px solid var(--border)}\
.default{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0,0,0,0);border:0}";

/// Allow, signing in at the identity provider whatever the fields hold, worded
/// as the app's own sign-in page words it. It posts `allow`, which a server
/// from before the button also takes, with the fields empty, as single sign-on.
const SSO_BUTTON: &str = "<button type=\"submit\" name=\"decision\" value=\"allow\" class=\"primary sso\" \
     formaction=\"/oauth/authorize?via=sso\" formnovalidate>Sign in with SSO</button>";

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
    // The fields are offered unless the browser's own password session is
    // what Allow uses.
    let sign_in_form = page.password_form && page.signed_in_as.is_none();
    if let Some(email) = page.signed_in_as {
        body.push_str(&format!("<p>Signed in as <strong>{}</strong>.</p>", escape(email)));
    }
    if page.signed_in_as.is_none() && (page.password_form || page.sso) {
        body.push_str("<p class=\"muted\">Sign in to the account to connect.</p>");
    }
    // As on the app's own sign-in page: single sign-on first, as the main
    // button, and the password form under it.
    let sso_beside_form = page.sso && sign_in_form;
    if sso_beside_form {
        // The form's default button, the one Enter in a field presses, is its
        // first submit button: this hidden one, so Enter signs in with the
        // email and password typed rather than with single sign-on.
        body.push_str(
            "<button type=\"submit\" name=\"decision\" value=\"allow\" class=\"default\" tabindex=\"-1\" aria-hidden=\"true\">Allow</button>",
        );
        body.push_str(SSO_BUTTON);
        body.push_str("<div class=\"divider\">or</div>");
    }
    if sign_in_form {
        // Required only beside single sign-on, where empty fields have a
        // button of their own; without it, Allow with them empty uses the
        // browser's password session.
        let required = if page.sso { " required" } else { "" };
        body.push_str(&format!(
            "<label for=\"email\">Email</label>\
             <input type=\"email\" id=\"email\" name=\"email\" autocomplete=\"username\" autocapitalize=\"none\"{required}>\
             <label for=\"password\">Password</label>\
             <input type=\"password\" id=\"password\" name=\"password\" autocomplete=\"current-password\"{required}>"
        ));
    }
    // The main button comes first, so it is the form's default where nothing
    // came before it; the row is laid out reversed to show Cancel on the left.
    body.push_str("<div class=\"actions\">");
    if page.sso && !sign_in_form {
        body.push_str(SSO_BUTTON);
    } else {
        // Beside single sign-on, the password's button is the second one.
        let class = if page.sso { "" } else { " class=\"primary\"" };
        body.push_str(&format!("<button type=\"submit\" name=\"decision\" value=\"allow\"{class}>Allow</button>"));
    }
    body.push_str("<button type=\"submit\" name=\"decision\" value=\"deny\" formnovalidate>Cancel</button></div></form>");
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

    /// The opening tag of the form's default button: its first submit button, which Enter presses.
    fn default_button(html: &str) -> &str {
        let first_submit = html.find("<button type=\"submit\"").unwrap();
        let rest = &html[first_submit..];
        &rest[..rest.find('>').unwrap() + 1]
    }

    const SSO: &str = "<button type=\"submit\" name=\"decision\" value=\"allow\" class=\"primary sso\" \
                       formaction=\"/oauth/authorize?via=sso\" formnovalidate>Sign in with SSO</button>";

    #[test]
    fn enter_allows_as_the_page_offers() {
        // With the fields, Enter in one signs in with them, single sign-on or not.
        for (signed_in_as, password_form, sso) in [(None, true, false), (None, true, true), (Some("alice@example.com"), true, false)] {
            let html = page(signed_in_as, password_form, sso);
            let button = default_button(&html);
            assert!(button.contains("value=\"allow\"") && !button.contains("formaction"), "{button}");
        }
        assert!(SSO.starts_with(default_button(&page(None, false, true))));
    }

    #[test]
    fn single_sign_on_has_its_own_button_whenever_it_is_on() {
        for (signed_in_as, password_form, sso) in
            [(None, true, false), (None, false, false), (Some("alice@example.com"), true, false), (None, true, true), (None, false, true)]
        {
            let html = page(signed_in_as, password_form, sso);
            assert_eq!(html.matches(SSO).count(), usize::from(sso), "{html}");
            assert_eq!(html.contains("single sign-on") || html.contains("SSO"), sso, "{html}");
        }
        // With single sign-on as the only way in, it is the button that allows.
        let html = page(None, false, true);
        assert_eq!(html.matches("value=\"allow\"").count(), 1, "{html}");
        assert!(html.contains("<p class=\"muted\">Sign in to the account to connect.</p>"));
    }

    #[test]
    fn beside_the_password_form_single_sign_on_comes_first() {
        let html = page(None, true, true);
        let sso = html.find(SSO).unwrap();
        let divider = html.find("<div class=\"divider\">or</div>").unwrap();
        let email = html.find("id=\"email\"").unwrap();
        assert!(sso < divider && divider < email, "{html}");
        // Its default button is hidden and out of the tab order; the fields
        // are needed only by the password's Allow, which is not the main button.
        assert!(html.contains("value=\"allow\" class=\"default\" tabindex=\"-1\" aria-hidden=\"true\">"));
        assert!(html.contains("autocapitalize=\"none\" required>") && html.contains("autocomplete=\"current-password\" required>"));
        assert!(html.contains("<button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button>"));
        assert!(html.contains("value=\"deny\" formnovalidate>Cancel"));
    }

    #[test]
    fn without_single_sign_on_allow_is_the_main_button_and_the_fields_may_stay_empty() {
        let html = page(None, true, false);
        assert!(html.contains("value=\"allow\" class=\"primary\">Allow</button>"));
        assert!(!html.contains(" required"));
        assert!(!html.contains("class=\"default\""));
    }

    #[test]
    fn the_password_form_shows_only_when_needed() {
        assert!(page(None, true, false).contains("type=\"password\""));
        assert!(page(None, true, true).contains("type=\"password\""));
        assert!(!page(None, false, true).contains("type=\"password\""));
        assert!(!page(Some("alice@example.com"), true, false).contains("type=\"password\""));
    }
}
