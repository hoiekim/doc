import { afterAll, afterEach, beforeAll, describe, expect, test } from "bun:test";
import { startServer, type Client, type TestServer } from "./harness";
import { signIn, startFakeProvider, type Person } from "./harness/oidc";

const ISSUER = "https://auth.example.test";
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
  return res.status;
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
  await t.stop();
  await idp.stop();
});

describe("API key authentication", () => {
  test("read-scoped key reads GET and read-only POST endpoints, and is refused on writes", async () => {
    const key = idp.issueApiKey(alice, ["read"]);

    const me = await api("GET", "/me", key.secret);
    expect(me.status).toBe(200);
    expect(me.body.data.user.email).toBe("alice@example.com");
    expect(idp.count("introspection")).toBe(1);

    // Cached within 60 s: second request does not hit /oauth/introspect again.
    const spaces = await api("GET", "/spaces", key.secret);
    expect(spaces.status).toBe(200);
    expect(idp.count("introspection")).toBe(1);

    // Read-only POST query works with read scope.
    const resolved = await api("POST", "/bases/resolve-pages", key.secret, { body: { ids: [] } });
    expect(resolved.status).toBe(200);

    // Mutating POST is refused with 403 forbidden.
    const write = await api("POST", "/pages", key.secret, { body: { spaceId: defaultSpaceId, title: "Nope" } });
    expect(write.status).toBe(403);
    expect(write.body.error.code).toBe("forbidden");
  });

  test("write-scoped key mutates (even with cross-origin Origin header) and is refused on reads", async () => {
    const key = idp.issueApiKey(alice, ["write"]);

    const created = await api("POST", "/pages", key.secret, {
      body: { spaceId: defaultSpaceId, title: "API Created" },
      headers: { Origin: "https://external.example.test" },
    });
    expect(created.status).toBe(200);
    expect(created.body.data.page.title).toBe("API Created");

    const read = await api("GET", "/spaces", key.secret);
    expect(read.status).toBe(403);
    expect(read.body.error.code).toBe("forbidden");
  });

  test("invalid, unknown, or unlinked-user API keys return 401", async () => {
    const unknown = await api("GET", "/me", "doc_key_nonexistent");
    expect(unknown.status).toBe(401);

    const ghost: Person = { sub: "usr_never_signed_in", username: "ghost", name: "Ghost", role: "member" };
    const ghostKey = idp.issueApiKey(ghost, ["read", "write"]);
    const res = await api("GET", "/me", ghostKey.secret);
    expect(res.status).toBe(401);
  });

  test("credential.revoked event immediately evicts cached introspection", async () => {
    const key = idp.issueApiKey(alice, ["read"]);
    expect((await api("GET", "/me", key.secret)).status).toBe(200);
    expect(idp.count("introspection")).toBe(1);

    // Revoke at the provider and push the credential.revoked event.
    idp.apiKeys.delete(key.secret);
    const eventJwt = idp.eventToken({
      "credential.revoked": { sub: alice.sub, id: key.id },
    });
    expect(await postEvent(eventJwt)).toBe(202);

    // Next request must re-introspect and fail with 401.
    expect((await api("GET", "/me", key.secret)).status).toBe(401);
    expect(idp.count("introspection")).toBe(2);
  });

  test("session-only auth routes return 403 for API keys", async () => {
    const key = idp.issueApiKey(alice, ["read", "write"]);
    expect((await api("GET", "/auth/sessions", key.secret)).status).toBe(403);
    expect((await api("POST", "/auth/logout", key.secret)).status).toBe(403);
  });
});
