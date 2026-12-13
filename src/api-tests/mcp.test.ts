import { Query, Update, col, now, seconds } from "@hoie/database-client";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { doc, select, startServer, type Client, type TestServer } from "./harness";
import { ISO, UUID, sha256 } from "./harness/admin";
import { createPage, createSpace, data } from "./harness/spaces-pages";

/*
 * The MCP connector: OAuth discovery, client registration, the consent page with a password, the token
 * endpoint, the JSON-RPC endpoint and its tools, and the grant as one of its person's sessions. Single sign-on
 * is off here (its consent is covered by the Rust tests of `mcp::oauth`).
 */

const BASE = "http://doc.test";
const REDIRECT = "https://agent.example/callback";
const tokenOf = (kind: string) => new RegExp(`^${kind}\\.[0-9a-f-]{36}\\.[A-Za-z0-9_-]{43}$`);

let t: TestServer;
let owner: Client;
let space: any;
let page: any;

const base64url = (bytes: ArrayBuffer | Uint8Array) => Buffer.from(bytes as ArrayBuffer).toString("base64url");
const challengeOf = (verifier: string) => base64url(new Bun.CryptoHasher("sha256").update(verifier).digest() as Uint8Array);

const json = async (res: Response) => ({ status: res.status, body: await res.json() });

const register = async (client: Client, body: Record<string, unknown>) =>
  json(await client.fetch("/oauth/register", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) }));

const form = (fields: Record<string, string>) => new URLSearchParams(fields).toString();

const tokenRequest = (client: Client, fields: Record<string, string>, headers: Record<string, string> = {}) =>
  client.fetch("/oauth/token", { method: "POST", headers: { "content-type": "application/x-www-form-urlencoded", ...headers }, body: form(fields) });

const rpc = (client: Client, accessToken: string | null, body: unknown, headers: Record<string, string> = {}) =>
  client.fetch("/mcp", {
    method: "POST",
    headers: { "content-type": "application/json", ...(accessToken ? { authorization: `Bearer ${accessToken}` } : {}), ...headers },
    body: JSON.stringify(body),
  });

/** A connector, registered, with the PKCE verifier and state of its authorization request. */
interface Connector {
  clientId: string;
  verifier: string;
  params: Record<string, string>;
}

const connector = async (client: Client, name = "Agent"): Promise<Connector> => {
  const registered = await register(client, { client_name: name, redirect_uris: [REDIRECT], token_endpoint_auth_method: "none" });
  expect(registered.status).toBe(201);
  const verifier = base64url(crypto.getRandomValues(new Uint8Array(40)));
  return {
    clientId: registered.body.client_id,
    verifier,
    params: {
      response_type: "code",
      client_id: registered.body.client_id,
      redirect_uri: REDIRECT,
      code_challenge: challengeOf(verifier),
      code_challenge_method: "S256",
      state: "st-1",
      scope: "doc.read",
      resource: `${BASE}/mcp`,
    },
  };
};

/** The consent page's answer, posted the way the page's own form posts it. */
const decide = (client: Client, c: Connector, fields: Record<string, string>, headers: Record<string, string> = { "sec-fetch-site": "same-origin" }) =>
  client.fetch("/oauth/authorize", {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded", ...headers },
    body: form({ ...c.params, ...fields }),
  });

/** Allows `c` as owner@example.com, by the consent form's email and password; the code it is sent back with. */
const allow = async (client: Client, c: Connector, email = "owner@example.com", password = "owner-password") => {
  const res = await decide(client, c, { decision: "allow", email, password });
  expect(res.status).toBe(302);
  const location = new URL(res.headers.get("location")!);
  expect(`${location.origin}${location.pathname}`).toBe(REDIRECT);
  expect([...location.searchParams.keys()]).toEqual(["code", "state", "iss"]);
  expect(location.searchParams.get("state")).toBe("st-1");
  expect(location.searchParams.get("iss")).toBe(BASE);
  expect(location.searchParams.get("code")).toMatch(tokenOf("code"));
  return location.searchParams.get("code")!;
};

const exchange = (client: Client, c: Connector, code: string) =>
  tokenRequest(client, { grant_type: "authorization_code", code, redirect_uri: REDIRECT, code_verifier: c.verifier, client_id: c.clientId });

/** A connector allowed by the owner, with its first tokens. */
const connected = async (client: Client, name = "Agent") => {
  const c = await connector(client, name);
  const tokens = await json(await exchange(client, c, await allow(client, c)));
  expect(tokens.status).toBe(200);
  return { ...c, access: tokens.body.access_token as string, refresh: tokens.body.refresh_token as string };
};

const callTool = async (client: Client, accessToken: string, name: string, args: Record<string, unknown> = {}) => {
  const res = await json(await rpc(client, accessToken, { jsonrpc: "2.0", id: 7, method: "tools/call", params: { name, arguments: args } }));
  expect(res).toEqual({ status: 200, body: { jsonrpc: "2.0", id: 7, result: expect.anything() } });
  return res.body.result;
};

/** A tool's result as the server writes it: the structured content, and the same as pretty JSON text. */
const dataResult = (structured: unknown) => ({
  content: [{ type: "text", text: JSON.stringify(structured, null, 2) }],
  structuredContent: structured,
  isError: false,
});

const grantRows = (clientId: string) =>
  select(Query.table("sessions").filter(col("client_id").eq(clientId)).columns(["id", "code_hash", "access_hash", "refresh_hash", "expires_at"]));

beforeAll(async () => {
  t = await startServer();
  ({ owner } = await t.setupOwner());
  space = await createSpace(owner, "Library", "library");
  page = await createPage(owner, { spaceId: space.id, title: "Zeppelin notes", content: doc("Airships float on lifting gas.") });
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
          scopes_supported: ["doc.read"],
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
        scopes_supported: ["doc.read"],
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
        scope: "doc.read",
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
        scope: "doc.read",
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
    const noUris = await register(client, { client_name: "X" });
    expect(noUris.status).toBe(400);
    expect(noUris.body.error).toBe("invalid_redirect_uri");
    const plainHttp = await register(client, { redirect_uris: ["http://agent.example/cb"] });
    expect(plainHttp.status).toBe(400);
    expect(plainHttp.body.error).toBe("invalid_redirect_uri");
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
    expect(html).toContain("agent.example");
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

  test("a bad request from a known client goes back to it with the error", async () => {
    const client = t.client();
    const c = await connector(client);
    const res = await client.fetch(`/oauth/authorize?${form({ ...c.params, code_challenge_method: "plain" })}`);
    expect(res.status).toBe(302);
    const location = new URL(res.headers.get("location")!);
    expect(`${location.origin}${location.pathname}`).toBe(REDIRECT);
    expect(location.searchParams.get("error")).toBe("invalid_request");
    expect(location.searchParams.get("state")).toBe("st-1");
    expect(location.searchParams.get("iss")).toBe(BASE);
  });

  test("a post that did not come from this site is refused", async () => {
    const client = t.client();
    const c = await connector(client);
    const res = await decide(client, c, { decision: "allow", email: "owner@example.com", password: "owner-password" }, { "sec-fetch-site": "cross-site" });
    expect(res.status).toBe(403);
    expect(await res.text()).toContain("did not come from this site");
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
    const again = await json(await exchange(client, c, code));
    expect(again.status).toBe(400);
    expect(again.body.error).toBe("invalid_grant");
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

  test("a refresh token is replaced each time, and using one twice ends the connection", async () => {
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

  test("a confidential client must authenticate", async () => {
    const client = t.client();
    const registered = await register(client, { client_name: "Server agent", redirect_uris: [REDIRECT], token_endpoint_auth_method: "client_secret_basic" });
    const fields = { grant_type: "refresh_token", refresh_token: "refresh.x.y" };
    const wrong = await tokenRequest(client, fields, { authorization: `Basic ${btoa(`${registered.body.client_id}:nope`)}` });
    expect(wrong.headers.get("www-authenticate")).toBe('Basic realm="Doc"');
    expect(await json(wrong)).toEqual({ status: 401, body: { error: "invalid_client", error_description: "Client authentication failed." } });
    const right = await tokenRequest(client, fields, { authorization: `Basic ${btoa(`${registered.body.client_id}:${registered.body.client_secret}`)}` });
    expect(await json(right)).toEqual({ status: 400, body: { error: "invalid_grant", error_description: expect.any(String) } });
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
    expect(res.status).toBe(415);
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
      { id: listed!.id, userAgent: expect.stringMatching(/^Bun\//), ip: client.ip, createdAt: expect.stringMatching(ISO), lastSeenAt: expect.stringMatching(ISO), connector: "Listed agent", current: false },
    ]);

    expect((await owner.post("/auth/sessions/revoke", { id: listed!.id })).status).toBe(200);
    expect((await rpc(client, c.access, { jsonrpc: "2.0", id: 1, method: "ping" })).status).toBe(401);
    expect((await tokenRequest(client, { grant_type: "refresh_token", refresh_token: c.refresh, client_id: c.clientId })).status).toBe(400);
  });

  test("is not a browser session: its id as a cookie signs nobody in", async () => {
    const client = t.client();
    const c = await connected(client);
    const visitor = t.client();
    visitor.cookie = c.access.split(".")[2]!;
    expect((await visitor.get("/me")).status).toBe(401);
  });

  test("an expired access token is refused", async () => {
    const client = t.client();
    const c = await connected(client);
    await t.db.update(Update.table("sessions").filter(col("client_id").eq(c.clientId)).set("access_expires_at", now().sub(seconds(1))));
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

