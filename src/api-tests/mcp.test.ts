import { Query, Update, col, minutes, now, seconds } from "@hoie/database-client";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { doc, select, startServer, type Client, type TestServer } from "./harness";
import { ISO, UUID, sha256 } from "./harness/admin";
import {
  BASE,
  REDIRECT,
  allow,
  callTool,
  connected,
  connector,
  dataResult,
  decide,
  decideSso,
  exchange,
  form,
  grantRows,
  json,
  register,
  rpc,
  tokenOf,
  tokenRequest,
} from "./harness/mcp";
import { createPage, createSpace, data } from "./harness/spaces-pages";

/*
 * The MCP connector: OAuth discovery, client registration, the consent page with a password, the token
 * endpoint, the JSON-RPC endpoint and its tools, and the grant as one of its person's sessions. Single sign-on
 * is off here; its consent is in mcp-sso.test.ts.
 */

let t: TestServer;
let owner: Client;
let space: any;
let archive: any;
let page: any;
let child: any;
beforeAll(async () => {
  t = await startServer();
  ({ owner } = await t.setupOwner());
  space = await createSpace(owner, "Library", "library");
  archive = await createSpace(owner, "Archive", "archive");
  page = await createPage(owner, { spaceId: space.id, title: "Zeppelin notes", content: doc("Airships float on lifting gas.") });
  child = await createPage(owner, { spaceId: space.id, parentId: page.id, title: "Hangar", content: doc("Where the zeppelin sleeps.") });
  await createPage(owner, { spaceId: space.id, title: "Airship log", content: doc("A zeppelin went by.") });
  await createPage(owner, { spaceId: archive.id, title: "Old zeppelin", content: doc("Kept for the record.") });
  data(await owner.post("/comments", { pageId: page.id, body: doc("Check the gas figures.") }));
});

afterAll(async () => {
  await t.close();
});

describe("discovery", () => {
  test("the protected resource names this server as its authorization server", async () => {
    for (const path of ["/.well-known/oauth-protected-resource", "/.well-known/oauth-protected-resource/mcp"]) {
      expect(await json(await t.client().fetch(path))).toEqual({
        status: 200,
        body: {
          resource: `${BASE}/mcp`,
          authorization_servers: [BASE],
          scopes_supported: ["doc.read", "doc.write"],
          bearer_methods_supported: ["header"],
          resource_name: "Doc",
        },
      });
    }
  });

  test("the authorization server's metadata names its endpoints", async () => {
    expect(await json(await t.client().fetch("/.well-known/oauth-authorization-server"))).toEqual({
      status: 200,
      body: {
        issuer: BASE,
        authorization_endpoint: `${BASE}/oauth/authorize`,
        token_endpoint: `${BASE}/oauth/token`,
        registration_endpoint: `${BASE}/oauth/register`,
        scopes_supported: ["doc.read", "doc.write"],
        response_types_supported: ["code"],
        response_modes_supported: ["query"],
        grant_types_supported: ["authorization_code", "refresh_token"],
        token_endpoint_auth_methods_supported: ["none", "client_secret_post", "client_secret_basic"],
        code_challenge_methods_supported: ["S256"],
        authorization_response_iss_parameter_supported: true,
      },
    });
  });

  test("other methods are refused with what is allowed", async () => {
    const cases: [string, string, string][] = [
      ["POST", "/.well-known/oauth-authorization-server", "GET"],
      ["GET", "/oauth/register", "POST"],
      ["GET", "/oauth/token", "POST"],
      ["DELETE", "/oauth/authorize", "GET, POST"],
    ];
    for (const [method, path, allowed] of cases) {
      const res = await t.client().fetch(path, { method });
      expect(res.headers.get("allow")).toBe(allowed);
      expect(await json(res)).toEqual({ status: 405, body: { error: "invalid_request", error_description: "Method not allowed." } });
    }
    const res = await t.client().fetch("/mcp");
    expect(res.headers.get("allow")).toBe("POST");
    expect(await json(res)).toEqual({
      status: 405,
      body: { jsonrpc: "2.0", id: null, error: { code: -32600, message: "Method not allowed: this endpoint takes POST only." } },
    });
  });
});

describe("POST /oauth/register", () => {
  test("registers a public client", async () => {
    const before = Math.floor(Date.now() / 1000);
    const res = await register(t.client(), { client_name: "Claude", redirect_uris: [REDIRECT, "http://127.0.0.1:3000/cb"], token_endpoint_auth_method: "none" });
    expect(res).toEqual({
      status: 201,
      body: {
        client_id: expect.stringMatching(UUID),
        client_id_issued_at: expect.any(Number),
        client_name: "Claude",
        redirect_uris: [REDIRECT, "http://127.0.0.1:3000/cb"],
        grant_types: ["authorization_code", "refresh_token"],
        response_types: ["code"],
        token_endpoint_auth_method: "none",
        scope: "doc.read doc.write",
      },
    });
    expect(res.body.client_id_issued_at).toBeGreaterThanOrEqual(before);
    const [row] = await select(Query.table("oauth_clients").key([res.body.client_id]).columns(["name", "redirect_uris", "secret_hash"]));
    expect(row).toEqual({ name: "Claude", redirect_uris: [REDIRECT, "http://127.0.0.1:3000/cb"], secret_hash: null });
  });

  test("a confidential client gets a secret, kept only as its hash", async () => {
    const res = await register(t.client(), { client_name: "Server agent", redirect_uris: [REDIRECT], token_endpoint_auth_method: "client_secret_basic" });
    expect(res).toEqual({
      status: 201,
      body: {
        client_id: expect.stringMatching(UUID),
        client_id_issued_at: expect.any(Number),
        client_name: "Server agent",
        redirect_uris: [REDIRECT],
        grant_types: ["authorization_code", "refresh_token"],
        response_types: ["code"],
        token_endpoint_auth_method: "client_secret_basic",
        scope: "doc.read doc.write",
        client_secret: expect.stringMatching(tokenOf("secret")),
        client_secret_expires_at: 0,
      },
    });
    const [row] = await select(Query.table("oauth_clients").key([res.body.client_id]).columns(["secret_hash"]));
    expect(row!.secret_hash).toBe(sha256(res.body.client_secret.split(".")[2]));
  });

  test("refuses what it cannot register", async () => {
    const client = t.client();
    const refused = (status: number, error: string, description: string) => ({ status, body: { error, error_description: description } });
    expect(await json(await client.fetch("/oauth/register", { method: "POST", headers: { "content-type": "text/plain" }, body: "{}" }))).toEqual(
      refused(415, "invalid_client_metadata", "The registration must be sent as application/json."),
    );
    expect(await json(await client.fetch("/oauth/register", { method: "POST", headers: { "content-type": "application/json" }, body: "[]" }))).toEqual(
      refused(400, "invalid_client_metadata", "The registration must be a JSON object."),
    );
    expect(await register(client, { client_name: "X" })).toEqual(refused(400, "invalid_redirect_uri", "redirect_uris must list at least one URI."));
    expect(await register(client, { redirect_uris: ["http://agent.example/cb"] })).toEqual(
      refused(400, "invalid_redirect_uri", "This server does not send authorization codes to that redirect URI."),
    );
  });

  test("is rate limited per address", async () => {
    const client = t.client();
    for (let i = 0; i < 20; i++) expect((await register(client, { redirect_uris: [REDIRECT] })).status).toBe(201);
    expect(await register(client, { redirect_uris: [REDIRECT] })).toEqual({
      status: 429,
      body: { error: "temporarily_unavailable", error_description: "Too many requests. Try again in a minute." },
    });
  });
});

describe("the consent page", () => {
  test("names the client and where the code goes, and asks for a password", async () => {
    const client = t.client();
    const c = await connector(client, "Research <agent>");
    const res = await client.fetch(`/oauth/authorize?${form(c.params)}`);
    expect(res.status).toBe(200);
    expect(res.headers.get("content-security-policy")).toBe(
      "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' https://agent.example; frame-ancestors 'none'; base-uri 'none'",
    );
    const html = await res.text();
    expect(html).toContain("Research &lt;agent&gt;");
    expect(html).not.toContain("Research <agent>");
    expect(html).toContain("<p>Access goes to <strong>agent.example</strong>.");
    expect(html).toContain('<form method="post" action="/oauth/authorize"');
    expect(html).toContain('name="password"');
    for (const [name, value] of Object.entries(c.params)) expect(html).toContain(`name="${name}" value="${value}"`);
  });

  test("an unknown client or redirect is refused on a page of its own", async () => {
    const client = t.client();
    const c = await connector(client);
    for (const params of [
      { ...c.params, client_id: "00000000-0000-4000-8000-000000000000" },
      { ...c.params, redirect_uri: "https://elsewhere.example/cb" },
    ]) {
      const res = await client.fetch(`/oauth/authorize?${form(params)}`);
      expect(res.status).toBe(400);
      expect(res.headers.get("location")).toBeNull();
    }
  });

  test("a bad request from a known client is refused on a page too: nothing goes to a redirect URI unasked", async () => {
    const client = t.client();
    const c = await connector(client);
    for (const [params, message] of [
      [{ ...c.params, code_challenge_method: "plain" }, "PKCE with the S256 method is required."],
      [{ ...c.params, response_type: "token" }, "Only the code response type is supported."],
      [{ ...c.params, scope: "doc.read doc.admin" }, "The scopes are doc.read and doc.write."],
      [{ ...c.params, resource: "https://elsewhere.example/mcp" }, "This server issues tokens for its own MCP endpoint only."],
    ] as const) {
      const res = await client.fetch(`/oauth/authorize?${form(params)}`);
      expect(res.status).toBe(400);
      expect(res.headers.get("location")).toBeNull();
      expect(await res.text()).toContain(message);
    }
  });

  test("a post that did not come from this site is refused", async () => {
    const client = t.client();
    const c = await connector(client);
    const res = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "owner-password" }, { "sec-fetch-site": "cross-site" });
    expect(res.status).toBe(403);
    expect(await res.text()).toContain("did not come from this site");
    const neither = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "owner-password" }, {});
    expect(neither.status).toBe(403);
    const otherOrigin = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "owner-password" }, { origin: "https://agent.example" });
    expect(otherOrigin.status).toBe(403);
    expect(await grantRows(c.clientId)).toEqual([]);
    const fromOrigin = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "owner-password" }, { origin: BASE });
    expect(fromOrigin.status).toBe(302);
  });

  test("deny sends the client away with access_denied and starts no grant", async () => {
    const client = t.client();
    const c = await connector(client);
    const res = await decide(client, c, { decision: "deny" });
    expect(res.status).toBe(302);
    const location = new URL(res.headers.get("location")!);
    expect(Object.fromEntries(location.searchParams)).toEqual({
      error: "access_denied",
      error_description: "The user did not allow access.",
      state: "st-1",
      iss: BASE,
    });
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("its password sign-in shares the app's sign-in rate limit", async () => {
    const client = t.client();
    for (let i = 0; i < 10; i++) {
      expect((await client.post("/auth/login", { email: "owner@example.com", password: "wrong" })).status).toBe(401);
    }
    const c = await connector(client);
    const res = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "owner-password" });
    expect(res.status).toBe(429);
    expect(await res.text()).toContain("Too many sign-in attempts. Try again in a minute.");
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("without single sign-on its button is not offered, and a post of it shows the page again", async () => {
    const client = t.client();
    const c = await connector(client);
    expect(await (await client.fetch(`/oauth/authorize?${form(c.params)}`)).text()).not.toContain("via=sso");
    const res = await decideSso(client, c, { email: "owner@example.com", password: "owner-password" });
    expect(res.status).toBe(400);
    expect(res.headers.get("location")).toBeNull();
    expect(await res.text()).toContain("Single sign-on is not available. Sign in another way.");
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("a wrong password shows the page again with the error", async () => {
    const client = t.client();
    const c = await connector(client);
    const res = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "wrong" });
    expect(res.status).toBe(401);
    expect(await res.text()).toContain("Invalid credentials.");
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("with the fields empty, the browser's own session allows", async () => {
    const c = await connector(owner);
    const res = await decide(owner, c, { decision: "allow" });
    expect(res.status).toBe(302);
    expect(new URL(res.headers.get("location")!).searchParams.get("code")).toMatch(tokenOf("code"));
    const anonymous = t.client();
    const refused = await decide(anonymous, c, { decision: "allow" });
    expect(refused.status).toBe(401);
    expect(await refused.text()).toContain("Sign in to continue");
  });
});

describe("POST /oauth/token", () => {
  test("a code is exchanged once, with its verifier, for tokens", async () => {
    const client = t.client();
    const c = await connector(client);
    const code = await allow(client, c);
    expect(await json(await tokenRequest(client, { grant_type: "authorization_code", code, redirect_uri: REDIRECT, code_verifier: "x".repeat(43), client_id: c.clientId }))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The PKCE code verifier does not match." },
    });
    const res = await json(await exchange(client, c, code));
    expect(res).toEqual({
      status: 200,
      body: {
        access_token: expect.stringMatching(tokenOf("access")),
        token_type: "Bearer",
        expires_in: 3600,
        refresh_token: expect.stringMatching(tokenOf("refresh")),
        scope: "doc.read",
      },
    });
    expect(await json(await exchange(client, c, code))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The code is not valid or has expired." },
    });
    // Only hashes are kept.
    const [row] = await grantRows(c.clientId);
    expect(row).toEqual({
      id: res.body.access_token.split(".")[1],
      code_hash: null,
      access_hash: sha256(res.body.access_token.split(".")[2]),
      refresh_hash: sha256(res.body.refresh_token.split(".")[2]),
      expires_at: expect.any(Date),
    });
    expect(row!.expires_at.getTime() - Date.now()).toBeGreaterThan(29 * 24 * 3600 * 1000);
  });

  test("a code and a refresh token work only for the client they were issued to", async () => {
    const client = t.client();
    const a = await connector(client, "Agent A");
    const b = await connector(client, "Agent B");
    const code = await allow(client, a);
    // B presents A's code with A's verifier: no client can spend another's code.
    expect(
      await json(await tokenRequest(client, { grant_type: "authorization_code", code, redirect_uri: REDIRECT, code_verifier: a.verifier, client_id: b.clientId })),
    ).toEqual({ status: 400, body: { error: "invalid_grant", error_description: "The code is not valid or has expired." } });
    const tokens = await json(await exchange(client, a, code));
    expect(tokens.status).toBe(200);
    expect(await json(await tokenRequest(client, { grant_type: "refresh_token", refresh_token: tokens.body.refresh_token, client_id: b.clientId }))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The refresh token is not valid or has expired." },
    });
    // A's grant is untouched by either attempt.
    expect((await tokenRequest(client, { grant_type: "refresh_token", refresh_token: tokens.body.refresh_token, client_id: a.clientId })).status).toBe(200);
  });

  test("a code is exchanged with the redirect URI its request named", async () => {
    const client = t.client();
    const c = await connector(client);
    const code = await allow(client, c);
    const fields = { grant_type: "authorization_code", code, code_verifier: c.verifier, client_id: c.clientId };
    expect(await json(await tokenRequest(client, { ...fields, redirect_uri: "https://agent.example/other" }))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "redirect_uri does not match the authorization request." },
    });
    expect(await json(await tokenRequest(client, fields))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "redirect_uri is required: the authorization request named one." },
    });
    expect((await exchange(client, c, code)).status).toBe(200);

    // A request that named none, from a client with one redirect URI, is exchanged without one.
    const unnamed = await connector(client);
    delete unnamed.params.redirect_uri;
    const unnamedCode = await allow(client, unnamed);
    const res = await tokenRequest(client, { grant_type: "authorization_code", code: unnamedCode, code_verifier: unnamed.verifier, client_id: unnamed.clientId });
    expect(res.status).toBe(200);
  });

  test("a loopback redirect URI is matched on any port", async () => {
    const client = t.client();
    const registered = await register(client, { client_name: "Local agent", redirect_uris: ["http://127.0.0.1/callback"], token_endpoint_auth_method: "none" });
    const c = await connector(client);
    const params = { ...c.params, client_id: registered.body.client_id, redirect_uri: "http://127.0.0.1:51234/callback" };
    const res = await client.fetch(`/oauth/authorize?${new URLSearchParams(params)}`);
    expect(res.status).toBe(200);
    expect(await res.text()).toContain("<strong>127.0.0.1:51234 on this computer</strong>");
    const other = await client.fetch(`/oauth/authorize?${new URLSearchParams({ ...params, redirect_uri: "http://127.0.0.1:51234/other" })}`);
    expect(other.status).toBe(400);
    expect(await other.text()).toContain("The redirect URI is not one this client registered.");
  });

  test("a client that gets tokens is kept for as long as they can be refreshed", async () => {
    const client = t.client();
    const c = await connector(client);
    const code = await allow(client, c);
    const soon = () => t.db.update(Update.table("oauth_clients").key([c.clientId]).set("expires_at", now().add(minutes(1))));
    const kept = async () => {
      const [row] = await select(Query.table("oauth_clients").key([c.clientId]).columns(["expires_at"]));
      const days = (row!.expires_at.getTime() - Date.now()) / (24 * 3600 * 1000);
      expect(days).toBeGreaterThan(30.99);
      expect(days).toBeLessThan(31.01);
    };
    await soon();
    const tokens = await json(await exchange(client, c, code));
    expect(tokens.status).toBe(200);
    await kept();
    await soon();
    expect((await tokenRequest(client, { grant_type: "refresh_token", refresh_token: tokens.body.refresh_token, client_id: c.clientId })).status).toBe(200);
    await kept();
  });

  test("a refresh token is replaced each time, and the one last replaced, used again, ends the connection", async () => {
    const client = t.client();
    const c = await connected(client);
    const first = await json(await tokenRequest(client, { grant_type: "refresh_token", refresh_token: c.refresh, client_id: c.clientId }));
    expect(first.status).toBe(200);
    expect(first.body.refresh_token).not.toBe(c.refresh);
    expect(first.body.access_token).not.toBe(c.access);
    // The access token it replaced no longer works.
    expect((await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(401);
    expect((await json(await rpc(client, first.body.access_token, { jsonrpc: "2.0", id: 1, method: "ping" }))).body).toEqual({ jsonrpc: "2.0", id: 1, result: {} });

    expect(await json(await tokenRequest(client, { grant_type: "refresh_token", refresh_token: c.refresh, client_id: c.clientId }))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The refresh token has already been used: the connection has ended." },
    });
    expect((await rpc(client, first.body.access_token, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(401);
    expect(await grantRows(c.clientId)).toEqual([]);
  });

  test("a made-up refresh token for a grant is refused without ending it", async () => {
    const client = t.client();
    const c = await connected(client);
    const forged = `refresh.${c.refresh.split(".")[1]}.${"A".repeat(43)}`;
    expect(await json(await tokenRequest(client, { grant_type: "refresh_token", refresh_token: forged, client_id: c.clientId }))).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "The refresh token is not valid or has expired." },
    });
    expect((await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(200);
    expect((await tokenRequest(client, { grant_type: "refresh_token", refresh_token: c.refresh, client_id: c.clientId })).status).toBe(200);
  });

  test("a confidential client must authenticate", async () => {
    const client = t.client();
    const registered = await register(client, { client_name: "Server agent", redirect_uris: [REDIRECT], token_endpoint_auth_method: "client_secret_basic" });
    const fields = { grant_type: "refresh_token", refresh_token: "refresh.x.y" };
    const wrong = await tokenRequest(client, fields, { authorization: `Basic ${btoa(`${registered.body.client_id}:nope`)}` });
    expect(wrong.headers.get("www-authenticate")).toBe('Basic realm="Doc"');
    expect(await json(wrong)).toEqual({ status: 401, body: { error: "invalid_client", error_description: "Client authentication failed." } });
    const right = await tokenRequest(client, fields, { authorization: `Basic ${btoa(`${registered.body.client_id}:${registered.body.client_secret}`)}` });
    expect(await json(right)).toEqual({ status: 400, body: { error: "invalid_grant", error_description: "The refresh token is not valid or has expired." } });
  });

  test("refuses other grant types and bodies", async () => {
    const client = t.client();
    const c = await connector(client);
    expect(await json(await tokenRequest(client, { grant_type: "password", client_id: c.clientId }))).toEqual({
      status: 400,
      body: { error: "unsupported_grant_type", error_description: "Only authorization_code and refresh_token are supported." },
    });
    expect(await json(await client.fetch("/oauth/token", { method: "POST", headers: { "content-type": "application/json" }, body: "{}" }))).toEqual({
      status: 415,
      body: { error: "invalid_request", error_description: "Expected a form body." },
    });
  });
});

describe("POST /mcp", () => {
  test("without a valid token, the answer points to discovery", async () => {
    const client = t.client();
    const missing = await rpc(client, null, { jsonrpc: "2.0", id: 1, method: "ping" });
    expect(missing.headers.get("www-authenticate")).toBe(`Bearer resource_metadata="${BASE}/.well-known/oauth-protected-resource", scope="doc.read"`);
    expect(await json(missing)).toEqual({ status: 401, body: { jsonrpc: "2.0", id: null, error: { code: -32600, message: "Authorization required." } } });
    const invalid = await rpc(client, "access.00000000-0000-4000-8000-000000000000.xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx", { jsonrpc: "2.0", id: 1, method: "ping" });
    expect(invalid.headers.get("www-authenticate")).toBe(
      `Bearer resource_metadata="${BASE}/.well-known/oauth-protected-resource", scope="doc.read", error="invalid_token"`,
    );
    expect(await json(invalid)).toEqual({ status: 401, body: { jsonrpc: "2.0", id: null, error: { code: -32600, message: "The access token is not valid." } } });
  });

  test("initializes, lists its tools, and takes notifications", async () => {
    const client = t.client();
    const c = await connected(client);
    const init = await json(await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "initialize", params: { protocolVersion: "2025-06-18" } }));
    expect(init).toEqual({
      status: 200,
      body: {
        jsonrpc: "2.0",
        id: 1,
        result: {
          protocolVersion: "2025-06-18",
          capabilities: { tools: { listChanged: false } },
          serverInfo: { name: "doc", title: "Doc", version: expect.any(String) },
          instructions: expect.stringContaining("Read-only"),
        },
      },
    });
    const notified = await rpc(client, c.access, { jsonrpc: "2.0", method: "notifications/initialized" });
    expect(notified.status).toBe(202);
    expect(await notified.text()).toBe("");
    const list = await json(await rpc(client, c.access, { jsonrpc: "2.0", id: 2, method: "tools/list" }));
    expect(list.body.result.tools.map((tool: any) => [tool.name, tool.annotations.readOnlyHint])).toEqual([
      ["search_pages", true],
      ["list_spaces", true],
      ["list_pages", true],
      ["recent_pages", true],
      ["read_page", true],
      ["list_comments", true],
    ]);
  });

  test("its tools answer what the app answers the same person", async () => {
    const client = t.client();
    const c = await connected(client);
    expect(await callTool(client, c.access, "search_pages", { query: "zeppelin" })).toEqual(dataResult({ items: data(await owner.get("/search?q=zeppelin")) }));
    expect(await callTool(client, c.access, "list_spaces")).toEqual(dataResult({ items: data(await owner.get("/spaces")) }));

    const shown = data(await owner.get(`/pages/${page.id}`));
    const exported = await (await owner.raw("GET", `/pages/${page.id}/export?format=markdown`)).text();
    const read = await callTool(client, c.access, "read_page", { pageId: page.id });
    expect(read).toEqual({
      content: [{ type: "text", text: exported }],
      structuredContent: {
        page: {
          id: page.id,
          slugId: shown.page.slugId,
          title: "Zeppelin notes",
          icon: shown.page.icon,
          parentId: null,
          isBase: shown.page.isBase,
          createdAt: expect.stringMatching(ISO),
          updatedAt: expect.stringMatching(ISO),
          creator: shown.page.creator,
          lastEditor: shown.page.lastEditor,
          space: { id: space.id, name: "Library" },
          breadcrumbs: shown.breadcrumbs,
        },
        markdown: exported,
        truncated: false,
      },
      isError: false,
    });
    expect(exported).toContain("Airships float on lifting gas.");
  });

  test("each tool passes its arguments to the app's route, and each argument changes the answer", async () => {
    const client = t.client();
    const c = await connected(client);
    const asList = (value: unknown) => (Array.isArray(value) ? { items: value } : value);
    const cases: [string, Record<string, unknown>, string][] = [
      ["search_pages", { query: "zeppelin" }, "/search?q=zeppelin"],
      ["search_pages", { query: "zeppelin", titleOnly: true }, "/search?q=zeppelin&titleOnly=true"],
      ["search_pages", { query: "zeppelin", spaceId: archive.id }, `/search?q=zeppelin&spaceId=${archive.id}`],
      ["search_pages", { query: "zeppelin", limit: 1, offset: 1 }, "/search?q=zeppelin&limit=1&offset=1"],
      ["list_pages", { spaceId: space.id }, `/spaces/${space.id}/pages`],
      ["list_pages", { spaceId: space.id, parentId: page.id }, `/spaces/${space.id}/pages?parentId=${page.id}`],
      ["recent_pages", {}, "/pages/recent"],
      ["recent_pages", { spaceId: archive.id }, `/pages/recent?spaceId=${archive.id}`],
      ["recent_pages", { limit: 1, offset: 1 }, "/pages/recent?limit=1&offset=1"],
      ["list_comments", { pageId: page.id }, `/pages/${page.id}/comments`],
    ];
    const answers = new Map<string, string>();
    for (const [name, args, path] of cases) {
      const expected = asList(data(await owner.get(path)));
      expect(await callTool(client, c.access, name, args)).toEqual(dataResult(expected));
      answers.set(`${name} ${JSON.stringify(args)}`, JSON.stringify(expected));
    }
    // On this data every optional argument changes what the route answers, so one dropped or misnamed shows.
    const differ = (name: string, plain: Record<string, unknown>, given: Record<string, unknown>) =>
      expect(answers.get(`${name} ${JSON.stringify(given)}`)).not.toBe(answers.get(`${name} ${JSON.stringify(plain)}`));
    differ("search_pages", { query: "zeppelin" }, { query: "zeppelin", titleOnly: true });
    differ("search_pages", { query: "zeppelin" }, { query: "zeppelin", spaceId: archive.id });
    differ("search_pages", { query: "zeppelin" }, { query: "zeppelin", limit: 1, offset: 1 });
    differ("list_pages", { spaceId: space.id }, { spaceId: space.id, parentId: page.id });
    differ("recent_pages", {}, { spaceId: archive.id });
    differ("recent_pages", {}, { limit: 1, offset: 1 });
    expect(JSON.parse(answers.get(`list_pages ${JSON.stringify({ spaceId: space.id, parentId: page.id })}`)!).items.map((p: any) => p.id)).toEqual([child.id]);
    expect(JSON.parse(answers.get(`list_comments ${JSON.stringify({ pageId: page.id })}`)!).items).toHaveLength(1);
  });

  test("read_page cuts a long page at 100,000 characters, however large its export", async () => {
    const client = t.client();
    const c = await connected(client);
    // The tool reads (100,000 + 1) × 4 bytes of a route's answer, about 400 KB: past that, and in four-byte
    // characters, so a cap that took fewer bytes per character would cut the page short and mid-character.
    const long = await createPage(owner, { spaceId: archive.id, title: "Long", content: doc("😀".repeat(150_000)) });
    const read = await callTool(client, c.access, "read_page", { pageId: long.id });
    expect(read.isError).toBe(false);
    expect(read.structuredContent.truncated).toBe(true);
    expect([...read.structuredContent.markdown]).toHaveLength(100_000);
    expect(read.structuredContent.markdown).not.toContain("\uFFFD");
    const exported = await (await owner.raw("GET", `/pages/${long.id}/export?format=markdown`)).text();
    expect(exported.startsWith(read.structuredContent.markdown)).toBe(true);
    expect(read.content).toEqual([
      { type: "text", text: `${read.structuredContent.markdown}\n\n[The page is longer than 100000 characters; the rest is left out.]` },
    ]);
  });

  test("bad arguments and refusals are tool errors, unknown tools protocol errors", async () => {
    const client = t.client();
    const c = await connected(client);
    expect(await callTool(client, c.access, "search_pages", {})).toEqual({ content: [{ type: "text", text: "query is required." }], isError: true });
    expect(await callTool(client, c.access, "read_page", { pageId: "00000000-0000-4000-8000-000000000000" })).toEqual({
      content: [{ type: "text", text: "Page not found" }],
      isError: true,
    });
    const unknown = await json(await rpc(client, c.access, { jsonrpc: "2.0", id: 3, method: "tools/call", params: { name: "delete_page" } }));
    expect(unknown).toEqual({ status: 200, body: { jsonrpc: "2.0", id: 3, error: { code: -32602, message: "Unknown tool: delete_page" } } });
  });

  test("a body that is not JSON is refused", async () => {
    const client = t.client();
    const c = await connected(client);
    const res = await client.fetch("/mcp", { method: "POST", headers: { authorization: `Bearer ${c.access}`, "content-type": "text/plain" }, body: "hi" });
    expect(await json(res)).toEqual({ status: 415, body: { jsonrpc: "2.0", id: null, error: { code: -32700, message: "Expected a JSON body." } } });
  });
});

describe("the grant among its person's sessions", () => {
  test("is listed with the connector's name once its code is redeemed, and ends when revoked", async () => {
    const client = t.client();
    const pending = await connector(client, "Pending agent");
    await allow(client, pending);
    const c = await connected(client, "Listed agent");

    const sessions = data(await owner.get("/auth/sessions"));
    // The grant whose code is not redeemed yet is not listed.
    expect(sessions.filter((s: any) => s.connector === "Pending agent")).toEqual([]);
    const [listed] = await grantRows(c.clientId);
    expect(sessions.filter((s: any) => s.connector === "Listed agent")).toEqual([
      { id: listed!.id, userAgent: expect.stringMatching(/^Bun\//), ip: client.ip, createdAt: expect.stringMatching(ISO), lastSeenAt: expect.stringMatching(ISO), connector: "Listed agent", connectorAccess: "read", current: false },
    ]);

    expect((await owner.post("/auth/sessions/revoke", { id: listed!.id })).status).toBe(200);
    expect((await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(401);
    expect((await tokenRequest(client, { grant_type: "refresh_token", refresh_token: c.refresh, client_id: c.clientId })).status).toBe(400);
  });

  test("is not a browser session: a cookie that matches its token hash signs nobody in", async () => {
    const client = t.client();
    const c = await connected(client);
    // Grants carry a token hash nobody holds the value of; give this one a known value to present.
    const value = "x".repeat(43);
    await t.db.update(Update.table("sessions").whole().filter(col("client_id").eq(c.clientId)).set("token_hash", sha256(value)));
    const visitor = t.client();
    visitor.cookie = value;
    expect((await visitor.get("/me")).status).toBe(401);
    // The grant itself still works.
    expect((await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(200);
  });

  test("an expired access token is refused", async () => {
    const client = t.client();
    const c = await connected(client);
    await t.db.update(Update.table("sessions").whole().filter(col("client_id").eq(c.clientId)).set("access_expires_at", now().sub(seconds(1))));
    expect((await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(401);
  });

  test("a password change ends it", async () => {
    const { client: member } = await t.addMember(owner, "mover@example.com");
    const client = t.client();
    const c = await connector(client);
    const tokens = await json(await exchange(client, c, await allow(client, c, "mover@example.com", "member-password")));
    expect((await rpc(client, tokens.body.access_token, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(200);
    expect((await member.post("/auth/change-password", { currentPassword: "member-password", newPassword: "member-password-2" })).status).toBe(200);
    expect((await rpc(client, tokens.body.access_token, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(401);
  });
});

