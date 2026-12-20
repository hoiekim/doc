import { Query, Update, col, minutes, now } from "@hoie/database-client";
import { afterAll, afterEach, beforeAll, describe, expect, test } from "bun:test";
import { select, startServer, type Client, type TestServer } from "./harness";
import { BASE, REDIRECT, SSO_BUTTON, connector, decide, decideSso, exchange, grantRows, json, rpc, tokenOf, tokenRequest, type Connector } from "./harness/mcp";
import { finishLogin, signIn, startFakeProvider, startLogin, type AuthorizeOptions, type Person } from "./harness/oidc";

/*
 * An MCP connector's consent while single sign-on is on: Allow signs in at the provider for that grant alone,
 * the callback finishes the consent instead of starting a browser session, and the grant then follows the
 * provider like any session made through it (its events and the re-check of access).
 */

const ISSUER = "https://auth.example.test";
const CLEARED_LOGIN = "__Host-login=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0";
const CLEARED_CONSENT = "__Host-mcp-consent=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0";

const idp = startFakeProvider({ issuer: ISSUER });

let t: TestServer;
let owner: Client;

let people = 0;
const person = (changes: Partial<Person> = {}): Person => {
  const n = ++people;
  return { sub: `usr_c${n}`, username: `c${n}`, name: `Connector person ${n}`, ...changes };
};

/** The consent page's "Sign in with SSO": the browser goes to the provider with the consent held. */
const startConsent = async (browser: Client, c: Connector) => {
  const res = await decideSso(browser, c);
  expect(res.status).toBe(302);
  const provider = new URL(res.headers.get("location")!);
  return { res, provider, setCookies: res.headers.getSetCookie() };
};

/** The provider signs `who` in and sends the browser back to the callback; what the callback answered. */
const comeBack = async (browser: Client, provider: URL, who: Person, options: AuthorizeOptions = {}) =>
  finishLogin(browser, idp.authorize(provider, who, options).callback);

/** Where the callback sent the browser back to the connector, read as the client reads it. */
const backAtClient = (location: string | null) => {
  const url = new URL(location!);
  expect(`${url.origin}${url.pathname}`).toBe(REDIRECT);
  return Object.fromEntries(url.searchParams);
};

/** A connector connected by `who` through the provider, with its first tokens. */
const connectAs = async (who: Person) => {
  const app = t.client();
  const c = await connector(app);
  const browser = t.client();
  const { provider } = await startConsent(browser, c);
  const back = backAtClient((await comeBack(browser, provider, who)).location);
  const tokens = await json(await exchange(app, c, back.code!));
  expect(tokens.status).toBe(200);
  return { app, c, browser, access: tokens.body.access_token as string, refresh: tokens.body.refresh_token as string };
};

const ping = (client: Client, access: string) => rpc(client, access, { jsonrpc: "2.0", id: 1, method: "ping" });

beforeAll(async () => {
  t = await startServer({ env: idp.env });
  // The first person in sets the workspace up and owns it.
  ({ client: owner } = await signIn(t.base, idp, { sub: "usr_owner", username: "owner", name: "Owner", role: "owner" }));
});

afterEach(() => {
  idp.heal();
});

afterAll(async () => {
  await t.close();
  await idp.stop();
});

describe("Allow with single sign-on", () => {
  test("the consent page offers the provider's sign-in, and lets the form lead there", async () => {
    const app = t.client();
    const c = await connector(app);
    const res = await t.client().fetch(`/oauth/authorize?${new URLSearchParams(c.params)}`);
    expect(res.status).toBe(200);
    expect(res.headers.get("content-security-policy")).toBe(
      `default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https://agent.example ${ISSUER}; frame-ancestors 'none'; base-uri 'none'`,
    );
    const html = await res.text();
    expect(html).not.toContain('name="password"');
    // As on the app's sign-in page: a button that says so, and the one that allows.
    expect(html).toContain(SSO_BUTTON);
    expect(html.match(/value="allow"/g)).toEqual(['value="allow"']);
  });

  test("Allow with no fields, as a page from before the button posts it, still signs in at the provider", async () => {
    const c = await connector(t.client());
    const res = await decide(t.client(), c, { decision: "allow" });
    expect(res.status).toBe(302);
    const provider = new URL(res.headers.get("location")!);
    expect(`${provider.origin}${provider.pathname}`).toBe(`${ISSUER}/oauth/authorize`);
    expect(provider.searchParams.get("prompt")).toBe("login");
  });

  test("signs in at the provider for this grant alone, and sends the client a code", async () => {
    const app = t.client();
    const c = await connector(app);
    const browser = t.client();
    const { provider, setCookies } = await startConsent(browser, c);
    // A fresh sign-in, made for this consent, carrying the connector's return path.
    expect(`${provider.origin}${provider.pathname}`).toBe(`${ISSUER}/oauth/authorize`);
    expect(provider.searchParams.get("prompt")).toBe("login");
    expect(setCookies).toEqual([
      expect.stringMatching(/^__Host-login=[A-Za-z0-9_-]+; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=300$/),
      expect.stringMatching(/^__Host-mcp-consent=consent\.[0-9a-f-]{36}\.[A-Za-z0-9_-]{43}; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=300$/),
    ]);
    const held = await select(Query.table("oauth_consents").whole().filter(col("client_id").eq(c.clientId)).columns(["login_state"]));
    expect(held).toEqual([{ login_state: provider.searchParams.get("state") }]);

    const who = person({ sid: "ses_connect" });
    const finished = await comeBack(browser, provider, who);
    expect(finished.status).toBe(302);
    expect(finished.res.headers.get("cache-control")).toBe("no-store");
    expect(finished.setCookies).toEqual([CLEARED_CONSENT, CLEARED_LOGIN]);
    const back = backAtClient(finished.location);
    expect(back).toEqual({ code: expect.stringMatching(tokenOf("code")), state: "st-1", iss: BASE });
    // The browser itself is not signed in, and the consent is spent.
    expect(browser.cookie).toBeNull();
    expect(await select(Query.table("oauth_consents").whole().filter(col("client_id").eq(c.clientId)).columns(["id"]))).toEqual([]);

    const tokens = await json(await exchange(app, c, back.code!));
    expect(tokens.status).toBe(200);
    expect(await json(await ping(app, tokens.body.access_token))).toEqual({ status: 200, body: { jsonrpc: "2.0", id: 1, result: {} } });
    // The grant keeps the provider's session, to follow it.
    const [grant] = await select(
      Query.table("sessions").whole().filter(col("client_id").eq(c.clientId)).columns(["auth_sid", "auth_refresh_token", "auth_recheck_at", "connector"]),
    );
    expect(grant).toEqual({
      auth_sid: "ses_connect",
      auth_refresh_token: expect.any(String),
      auth_recheck_at: expect.any(Date),
      connector: { client: "Agent", redirectUri: REDIRECT, state: "st-1", challenge: c.params.code_challenge, redirectGiven: true, access: "read", via: "sso" },
    });
    const [user] = await select(Query.table("users").whole().filter(col("auth_sub").eq(who.sub)).columns(["id"]));
    expect(await select(Query.table("sessions").whole().filter(col("user_id").eq(user!.id)).columns(["client_id"]))).toEqual([{ client_id: c.clientId }]);
  });

  test("the access the person chose is held through the provider's sign-in and granted", async () => {
    const app = t.client();
    const c = await connector(app);
    const browser = t.client();
    const res = await decideSso(browser, c, { access: "write" });
    expect(res.status).toBe(302);
    const [held] = await select(Query.table("oauth_consents").whole().filter(col("client_id").eq(c.clientId)).columns(["request"]));
    expect(held!.request.access).toBe("write");
    const back = backAtClient((await comeBack(browser, new URL(res.headers.get("location")!), person())).location);
    const tokens = await json(await exchange(app, c, back.code!));
    expect(tokens).toEqual({
      status: 200,
      body: {
        access_token: expect.stringMatching(tokenOf("access")),
        token_type: "Bearer",
        expires_in: 3600,
        refresh_token: expect.stringMatching(tokenOf("refresh")),
        scope: "doc.read doc.write",
      },
    });
    const [grant] = await select(Query.table("sessions").whole().filter(col("client_id").eq(c.clientId)).columns(["connector"]));
    expect(grant!.connector.access).toBe("write");
  });

  test("the provider's refusals go back to the client as OAuth errors", async () => {
    const cases: [string, (browser: Client, provider: URL) => Promise<Awaited<ReturnType<typeof finishLogin>>>, Record<string, string>][] = [
      [
        "the person declined at the provider",
        (browser, provider) => finishLogin(browser, `/api/auth/callback?${new URLSearchParams({ error: "access_denied", state: provider.searchParams.get("state")! })}`),
        { error: "access_denied", error_description: "The user did not sign in." },
      ],
      [
        "the provider cannot be reached",
        (browser, provider) => {
          idp.hooks.token = () => new Response("down", { status: 503 });
          return comeBack(browser, provider, person());
        },
        { error: "temporarily_unavailable", error_description: "The sign-in service cannot be reached." },
      ],
      [
        "the provider gave no refresh token",
        (browser, provider) => comeBack(browser, provider, person(), { noRefreshToken: true }),
        { error: "server_error", error_description: "The sign-in service gave nothing to keep access checked with." },
      ],
    ];
    for (const [what, finish, expected] of cases) {
      const c = await connector(t.client());
      const browser = t.client();
      const { provider } = await startConsent(browser, c);
      const finished = await finish(browser, provider);
      expect({ what, status: finished.status, cookies: finished.setCookies }).toEqual({ what, status: 302, cookies: [CLEARED_CONSENT, CLEARED_LOGIN] });
      expect({ what, back: backAtClient(finished.location) }).toEqual({ what, back: { ...expected, state: "st-1", iss: BASE } });
      expect(await grantRows(c.clientId)).toEqual([]);
      idp.heal();
    }
  });

  test("a deactivated account cannot connect", async () => {
    const who = person();
    await signIn(t.base, idp, who);
    const [user] = await select(Query.table("users").whole().filter(col("auth_sub").eq(who.sub)).columns(["id"]));
    expect((await owner.post("/members/deactivate", { userId: user!.id })).status).toBe(200);
    const c = await connector(t.client());
    const browser = t.client();
    const { provider } = await startConsent(browser, c);
    const finished = await comeBack(browser, provider, who);
    expect(backAtClient(finished.location)).toEqual({
      error: "access_denied",
      error_description: "Single sign-on did not sign in an account that can connect.",
      state: "st-1",
      iss: BASE,
    });
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("a consent that is gone or not this browser's ends on a page of its own, with the cookies cleared", async () => {
    // Expired: the held consent was forgotten.
    {
      const c = await connector(t.client());
      const browser = t.client();
      const { provider } = await startConsent(browser, c);
      await t.db.update(Update.table("oauth_consents").whole().filter(col("client_id").eq(c.clientId)).set("expires_at", now().sub(minutes(1))));
      const res = await browser.fetch(idp.authorize(provider, person()).callback);
      expect(res.status).toBe(400);
      expect(res.headers.getSetCookie()).toEqual([CLEARED_CONSENT, CLEARED_LOGIN]);
      expect(await res.text()).toContain("The connection request has expired.");
      expect(await grantRows(c.clientId)).toEqual([]);
    }
    // Another browser's consent: this one holds the sign-in but not the consent cookie.
    {
      const c = await connector(t.client());
      const browser = t.client();
      const { provider } = await startConsent(browser, c);
      browser.cookies.delete("__Host-mcp-consent");
      const res = await browser.fetch(idp.authorize(provider, person()).callback);
      expect(res.status).toBe(400);
      expect(await res.text()).toContain("The connection request has expired.");
      expect(await grantRows(c.clientId)).toEqual([]);
    }
  });

  test("a consent is finished only by the provider sign-in started for it", async () => {
    // Two consents started in one browser; the consent cookie of the first is put back beside the second's sign-in.
    const first = await connector(t.client());
    const second = await connector(t.client());
    const browser = t.client();
    await startConsent(browser, first);
    const firstConsent = browser.cookies.get("__Host-mcp-consent")!;
    const { provider } = await startConsent(browser, second);
    browser.cookies.set("__Host-mcp-consent", firstConsent);
    const res = await browser.fetch(idp.authorize(provider, person()).callback);
    expect(res.status).toBe(400);
    expect(await res.text()).toContain("The connection request has expired.");
    expect(await grantRows(first.clientId)).toEqual([]);
    expect(await grantRows(second.clientId)).toEqual([]);
  });

  test("a code is not exchanged once the provider has stopped honouring the sign-in", async () => {
    const app = t.client();
    const c = await connector(app);
    const browser = t.client();
    const { provider } = await startConsent(browser, c);
    const back = backAtClient((await comeBack(browser, provider, person())).location);
    await t.db.update(Update.table("sessions").whole().filter(col("client_id").eq(c.clientId)).set("auth_recheck_at", now().sub(minutes(1))));
    idp.refreshTokens.clear();
    expect(await json(await exchange(app, c, back.code!))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The account is no longer available." },
    });
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("a browser sign-in cannot ask to come back as a connector's", async () => {
    const browser = t.client();
    const started = await startLogin(browser, "/oauth/authorize/sso");
    expect(started.saved?.returnTo ?? null).not.toBe("/oauth/authorize/sso");
    const finished = await finishLogin(browser, idp.authorize(started.authorize!, person()).callback);
    // An ordinary sign-in: a browser session, and no connector involved.
    expect(finished.status).toBe(302);
    expect(finished.location!.startsWith(REDIRECT)).toBe(false);
    expect(browser.cookie).not.toBeNull();
  });
});

describe("a grant made through the provider", () => {
  test("ends when the provider ends that session", async () => {
    const who = person({ sid: "ses_ended" });
    const { app, access } = await connectAs(who);
    expect((await ping(app, access)).status).toBe(200);
    const res = await t.client().raw("POST", "/auth/events", {
      body: idp.eventToken({ "session.ended": { sid: "ses_ended" } }),
      headers: { "Content-Type": "application/secevent+jwt" },
    });
    expect(res.status).toBe(202);
    await res.body?.cancel();
    expect((await ping(app, access)).status).toBe(401);
  });

  test("ends when the re-check of access finds the provider refuses it", async () => {
    const who = person();
    const { app, c, access } = await connectAs(who);
    await t.db.update(Update.table("sessions").whole().filter(col("client_id").eq(c.clientId)).set("auth_recheck_at", now().sub(minutes(1))));
    // The provider no longer honours the refresh token the grant holds.
    idp.refreshTokens.clear();
    expect((await ping(app, access)).status).toBe(401);
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("is not refreshed once the re-check finds the provider refuses it", async () => {
    const { app, c, refresh } = await connectAs(person());
    await t.db.update(Update.table("sessions").whole().filter(col("client_id").eq(c.clientId)).set("auth_recheck_at", now().sub(minutes(1))));
    idp.refreshTokens.clear();
    expect(await json(await tokenRequest(app, { grant_type: "refresh_token", refresh_token: refresh, client_id: c.clientId }))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The connection has ended." },
    });
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("goes on when the re-check succeeds", async () => {
    const who = person();
    const { app, c, access } = await connectAs(who);
    await t.db.update(Update.table("sessions").whole().filter(col("client_id").eq(c.clientId)).set("auth_recheck_at", now().sub(minutes(1))));
    expect((await ping(app, access)).status).toBe(200);
    const [row] = await select(Query.table("sessions").whole().filter(col("client_id").eq(c.clientId)).columns(["auth_recheck_at"]));
    expect(row!.auth_recheck_at.getTime()).toBeGreaterThan(Date.now());
  });
});
