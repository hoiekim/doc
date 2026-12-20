import { Query, col } from "@hoie/database-client";
import { expect } from "bun:test";
import type { Client } from "./client";
import { select } from "./server";

/*
 * Talking to the MCP connector as an MCP client and a browser do: registering, the consent page, the token
 * endpoint and JSON-RPC (mcp.test.ts, mcp-sso.test.ts).
 */

export const BASE = "http://doc.test";
export const REDIRECT = "https://agent.example/callback";
export const tokenOf = (kind: string) => new RegExp(`^${kind}\\.[0-9a-f-]{36}\\.[A-Za-z0-9_-]{43}$`);

export const base64url = (bytes: ArrayBuffer | Uint8Array) => Buffer.from(bytes as ArrayBuffer).toString("base64url");
export const challengeOf = (verifier: string) => base64url(new Bun.CryptoHasher("sha256").update(verifier).digest() as Uint8Array);

export const json = async (res: Response) => ({ status: res.status, body: await res.json() });

export const register = async (client: Client, body: Record<string, unknown>) =>
  json(await client.fetch("/oauth/register", { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) }));

export const form = (fields: Record<string, string>) => new URLSearchParams(fields).toString();

export const tokenRequest = (client: Client, fields: Record<string, string>, headers: Record<string, string> = {}) =>
  client.fetch("/oauth/token", { method: "POST", headers: { "content-type": "application/x-www-form-urlencoded", ...headers }, body: form(fields) });

export const rpc = (client: Client, accessToken: string | null, body: unknown, headers: Record<string, string> = {}) =>
  client.fetch("/mcp", {
    method: "POST",
    headers: { "content-type": "application/json", ...(accessToken ? { authorization: `Bearer ${accessToken}` } : {}), ...headers },
    body: JSON.stringify(body),
  });

/** A connector, registered, with the PKCE verifier and state of its authorization request. */
export interface Connector {
  clientId: string;
  verifier: string;
  params: Record<string, string>;
}

export const connector = async (client: Client, name = "Agent"): Promise<Connector> => {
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
export const decide = (
  client: Client,
  c: Connector,
  fields: Record<string, string>,
  headers: Record<string, string> = { "sec-fetch-site": "same-origin" },
  path = "/oauth/authorize",
) =>
  client.fetch(path, {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded", ...headers },
    body: form({ ...c.params, ...fields }),
  });

/** Where the consent page's "Sign in with SSO" button posts its `decision=allow`. */
export const SSO_ACTION = "/oauth/authorize?via=sso";

/** The consent page's "Sign in with SSO" button, posted with these other fields. */
export const decideSso = (client: Client, c: Connector, fields: Record<string, string> = {}) =>
  decide(client, c, { decision: "allow", ...fields }, undefined, SSO_ACTION);

/** The button as the page writes it. */
export const SSO_BUTTON =
  '<button type="submit" name="decision" value="allow" class="primary sso" formaction="/oauth/authorize?via=sso" formnovalidate>Sign in with SSO</button>';

/** What the person lets a connector do, as the consent form's `access` field names it. */
export type Access = "read" | "write";

/**
 * Allows `c` as owner@example.com, by the consent form's email and password, choosing `access` (left out of the
 * form when not given, as a page from before the choice posted it); the code it is sent back with.
 */
export const allow = async (client: Client, c: Connector, email = "owner@example.com", password = "owner-password", access?: Access) => {
  const res = await decide(client, c, { decision: "allow", email, password, ...(access ? { access } : {}) });
  expect(res.status).toBe(302);
  const location = new URL(res.headers.get("location")!);
  expect(`${location.origin}${location.pathname}`).toBe(REDIRECT);
  expect([...location.searchParams.keys()]).toEqual(["code", "state", "iss"]);
  expect(location.searchParams.get("state")).toBe("st-1");
  expect(location.searchParams.get("iss")).toBe(BASE);
  expect(location.searchParams.get("code")).toMatch(tokenOf("code"));
  return location.searchParams.get("code")!;
};

export const exchange = (client: Client, c: Connector, code: string) =>
  tokenRequest(client, { grant_type: "authorization_code", code, redirect_uri: REDIRECT, code_verifier: c.verifier, client_id: c.clientId });

/** A connector allowed by the owner, with its first tokens; `access` is what the owner chose on the consent page. */
export const connected = async (client: Client, name = "Agent", access?: Access) => {
  const c = await connector(client, name);
  const tokens = await json(await exchange(client, c, await allow(client, c, undefined, undefined, access)));
  expect(tokens.status).toBe(200);
  return { ...c, access: tokens.body.access_token as string, refresh: tokens.body.refresh_token as string };
};

export const callTool = async (client: Client, accessToken: string, name: string, args: Record<string, unknown> = {}) => {
  const res = await json(await rpc(client, accessToken, { jsonrpc: "2.0", id: 7, method: "tools/call", params: { name, arguments: args } }));
  expect(res).toEqual({ status: 200, body: { jsonrpc: "2.0", id: 7, result: expect.anything() } });
  return res.body.result;
};

/** A tool's result as the server writes it: the structured content, and the same as pretty JSON text. */
export const dataResult = (structured: unknown) => ({
  content: [{ type: "text", text: JSON.stringify(structured, null, 2) }],
  structuredContent: structured,
  isError: false,
});

/** The page fields a writing tool answers with, as `read_page` names them, from the app's own answer for the page. */
export const pageSummary = (page: Record<string, unknown>) =>
  Object.fromEntries(
    ["id", "slugId", "title", "icon", "parentId", "isBase", "createdAt", "updatedAt", "creator", "lastEditor"].filter((key) => key in page).map((key) => [key, page[key]]),
  );

export const grantRows = (clientId: string) =>
  select(Query.table("sessions").whole().filter(col("client_id").eq(clientId)).columns(["id", "code_hash", "access_hash", "refresh_hash", "expires_at"]));
