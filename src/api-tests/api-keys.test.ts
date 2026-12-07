import { afterAll, afterEach, beforeAll, describe, expect, test } from "bun:test";
import { startServer, type Client, type TestServer } from "./harness";
import { signIn, startFakeProvider, type Person } from "./harness/oidc";

const ISSUER = "https://auth.example.test";
const UNAUTHORIZED = { error: { code: "unauthorized", message: "Sign in required" } };
const MISSING_SCOPE = { error: { code: "forbidden", message: "API key lacks the required scope" } };
const SESSION_REQUIRED = { error: { code: "forbidden", message: "Session required" } };

const idp = startFakeProvider({ issuer: ISSUER });

let t: TestServer;
let alice: Person;
let aliceClient: Client;
let defaultSpaceId: string;

const postEvent = async (token: string) => {
  const res = await t.client().raw("POST", "/auth/events", {
    body: token,
    headers: { "Content-Type": "application/secevent+jwt" },
  });
  const text = await res.text();
  return { status: res.status, body: text ? JSON.parse(text) : null };
};

const api = async (method: string, path: string, token: string, opts: { body?: unknown; headers?: Record<string, string> } = {}) => {
  const headers: Record<string, string> = {
    Authorization: `Bearer ${token}`,
    ...(opts.body === undefined ? {} : { "Content-Type": "application/json" }),
    ...opts.headers,
  };
  const res = await t.client().raw(method, path, {
    headers,
    body: opts.body === undefined ? undefined : JSON.stringify(opts.body),
  });
  const text = await res.text();
  return { status: res.status, body: text ? JSON.parse(text) : null };
};

beforeAll(async () => {
  t = await startServer({ env: idp.env });
  alice = { sub: "usr_alice", username: "alice", name: "Alice", role: "owner" };
  aliceClient = (await signIn(t.base, idp, alice)).client;
  const me = await aliceClient.get("/me");
  defaultSpaceId = me.body.data.workspace.defaultSpaceId;
});

afterEach(() => {
  idp.heal();
  idp.clearRequests();
});

afterAll(async () => {
  await t.close();
  await idp.stop();
});

describe("API key authentication", () => {
  test("read-scoped key reads GET and read-only POST endpoints, and is refused on writes", async () => {
    const key = idp.issueApiKey(alice, ["read"]);

    const me = await api("GET", "/me", key.secret);
    expect(me.status).toBe(200);
    expect(me.body.data.user).toMatchObject({
      email: "alice@example.com",
      name: "Alice",
      role: "owner",
      ssoManaged: true,
    });
    expect(idp.count("introspection")).toBe(1);

    // Cached within 60 s: second request does not hit /oauth/introspect again.
    const spaces = await api("GET", "/spaces", key.secret);
    expect(spaces.status).toBe(200);
    expect(Array.isArray(spaces.body.data)).toBe(true);
    expect(idp.count("introspection")).toBe(1);

    // Read-only POST query works with read scope.
    const resolved = await api("POST", "/bases/resolve-pages", key.secret, { body: { ids: [] } });
    expect(resolved.status).toBe(200);
    expect(resolved.body).toEqual({ data: { pages: {} } });

    // Mutating POST is refused with 403 forbidden.
    const write = await api("POST", "/pages", key.secret, { body: { spaceId: defaultSpaceId, title: "Nope" } });
    expect(write.status).toBe(403);
    expect(write.body).toEqual(MISSING_SCOPE);
  });

  test("write-scoped key mutates (even with cross-origin Origin header) and is refused on reads including public_get file downloads", async () => {
    const key = idp.issueApiKey(alice, ["write"]);

    const created = await api("POST", "/pages", key.secret, {
      body: { spaceId: defaultSpaceId, title: "API Created" },
      headers: { Origin: "https://external.example.test" },
    });
    expect(created.status).toBe(200);
    expect(created.body.data.page).toMatchObject({
      spaceId: defaultSpaceId,
      title: "API Created",
    });

    const read = await api("GET", "/spaces", key.secret);
    expect(read.status).toBe(403);
    expect(read.body).toEqual(MISSING_SCOPE);

    // public_get routes (such as /files/:id/:name) must still enforce read scope when a Bearer key is presented.
    const fileDownload = await api("GET", "/files/00000000-0000-0000-0000-000000000000/secret.txt", key.secret);
    expect(fileDownload.status).toBe(403);
    expect(fileDownload.body).toEqual(MISSING_SCOPE);
  });

  test("invalid, unknown, or unlinked-user API keys return 401", async () => {
    const unknown = await api("GET", "/me", "doc_key_nonexistent");
    expect(unknown.status).toBe(401);
    expect(unknown.body).toEqual(UNAUTHORIZED);

    const ghost: Person = { sub: "usr_never_signed_in", username: "ghost", name: "Ghost", role: "member" };
    const ghostKey = idp.issueApiKey(ghost, ["read", "write"]);
    const res = await api("GET", "/me", ghostKey.secret);
    expect(res.status).toBe(401);
    expect(res.body).toEqual(UNAUTHORIZED);
  });

  test("credential.revoked event evicts only the revoked key and keeps sibling keys cached", async () => {
    const key1 = idp.issueApiKey(alice, ["read"]);
    const key2 = idp.issueApiKey(alice, ["read"]);
    expect((await api("GET", "/me", key1.secret)).status).toBe(200);
    expect((await api("GET", "/me", key2.secret)).status).toBe(200);
    expect(idp.count("introspection")).toBe(2);

    // Revoke key1 at the provider and push credential.revoked naming both sub and id.
    idp.apiKeys.delete(key1.secret);
    const eventJwt = idp.eventToken({
      "credential.revoked": { sub: alice.sub, id: key1.id },
    });
    const ev = await postEvent(eventJwt);
    expect(ev.status).toBe(202);
    expect(ev.body).toEqual({ data: {} });

    // key1 must re-introspect and fail with 401.
    const revoked = await api("GET", "/me", key1.secret);
    expect(revoked.status).toBe(401);
    expect(revoked.body).toEqual(UNAUTHORIZED);
    expect(idp.count("introspection")).toBe(3);

    // key2 must remain cached (no extra introspection call).
    const sibling = await api("GET", "/me", key2.secret);
    expect(sibling.status).toBe(200);
    expect(idp.count("introspection")).toBe(3);
  });

  test("introspected role changes are applied immediately without waiting for access.changed", async () => {
    const bob: Person = { sub: "usr_bob", username: "bob", name: "Bob", role: "admin" };
    await signIn(t.base, idp, bob);

    // Provider now reports bob as a member on introspection.
    const demotedBob: Person = { ...bob, role: "member" };
    const key = idp.issueApiKey(demotedBob, ["read", "write"]);

    const me = await api("GET", "/me", key.secret);
    expect(me.status).toBe(200);
    expect(me.body.data.user.role).toBe("member");

    const update = await api("POST", "/workspace/update", key.secret, { body: { name: "Hacked" } });
    expect(update.status).toBe(403);
    expect(update.body).toEqual({ error: { code: "forbidden", message: "Only workspace admins can do this" } });
  });

  test("session-only auth routes return 403 for API keys", async () => {
    const key = idp.issueApiKey(alice, ["read", "write"]);
    const sessions = await api("GET", "/auth/sessions", key.secret);
    expect(sessions.status).toBe(403);
    expect(sessions.body).toEqual(SESSION_REQUIRED);

    const logout = await api("POST", "/auth/logout", key.secret);
    expect(logout.status).toBe(403);
    expect(logout.body).toEqual(SESSION_REQUIRED);
  });
});
