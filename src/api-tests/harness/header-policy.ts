/**
 * The server's header policy, as a table: for every kind of answer the server gives, the headers it
 * carries and their values, read from where the server sets them (`src/server/src`), with a pointer to
 * that code. `check` holds an answer against it. The suite's clients run every answer they receive
 * through it (`Client` in client.ts, the `rawRequest` helpers of raw-http.ts and admin.ts, `checkedFetch`
 * for anything else; src/api-tests/README.md lists what is left unchecked), so a test fails when an answer
 *
 * - is missing a header its kind carries, or has another value for it;
 * - carries a header its kind does not list and that is not one of the `TRANSPORT` headers hyper adds on
 *   its own (a header the server starts sending is caught as surely as one it stops sending);
 * - sets a cookie other than the ones below, or one of them with other attributes;
 * - is of no kind the table knows.
 *
 * Changing this table changes what the server is held to: do it with the server change that makes it so.
 */

/** A header's value: exactly this text, or text this pattern matches. */
type Value = string | RegExp;

interface Kind {
  /** Where the server makes this answer. */
  where: string;
  /** Headers every answer of the kind carries. */
  required: Record<string, Value>;
  /** Headers it may carry. */
  optional?: Record<string, Value>;
  /** Whether `Set-Cookie` may appear, and which cookies. */
  cookies?: CookieName[];
}

export interface Answer {
  method: string;
  /** The path asked for, as sent (a query is ignored). */
  path: string;
  status: number;
  /** Header names lower-cased; `set-cookie` as a list. */
  headers: Headers | Record<string, string>;
  /** `Set-Cookie` values, when `headers` is a record (which cannot hold them apart). */
  setCookies?: string[];
  /** The server's `APP_URL`, which decides whether cookies are `Secure` (`config.rs`); unknown when absent. */
  appUrl?: string;
}

/**
 * Headers hyper writes itself on any answer, whatever the server's code sets: the date, the length of
 * the body (or chunked encoding when the length is not known in advance: streamed exports), and
 * `Connection` when it closes the connection or answers a request that named one. hyper writes no
 * `Server` or `Keep-Alive` header, so neither is allowed.
 */
export const TRANSPORT = new Set(["date", "content-length", "transfer-encoding", "connection"]);

/**
 * The cookies the server sets: the session (auth.rs:52), the sign-in in progress (auth_client.rs:59), and an
 * MCP connector's consent waiting on its single sign-on (mcp/oauth.rs, `consent_cookie`).
 */
type CookieName = "session" | "__Host-login" | "__Host-mcp-consent";

const NOSNIFF = { "x-content-type-options": "nosniff" };
const HTTP_DATE = /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d\d (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d\d:\d\d:\d\d GMT$/;
/** `content_disposition` (files.rs:80): an ASCII fallback name and the real one in `filename*`. */
const disposition = (kind: string) => new RegExp(`^${kind}; filename="[\\x20-\\x7e]*"; filename\\*=UTF-8''\\S*$`);
const RANGE = /^bytes (\d+-\d+|\*)\/\d+$/;
/** The app shell's policy (static_files.rs:22-39); its exact text is pinned in static.test.ts (`APP_CSP`). */
const APP_CSP = /^default-src 'self'; script-src 'self' https:\/\/\S+; .*; frame-ancestors 'self'$/;
/**
 * The MCP connector's consent and error pages (mcp/oauth.rs, `content_security_policy`): no script, and a
 * form that may lead to this site and the origins of the client's redirect and the provider's sign-in.
 */
const CONSENT_CSP = /^default-src 'none'; style-src 'unsafe-inline'; form-action 'self'( \S+)*; frame-ancestors 'none'; base-uri 'none'$/;
/** Other pages (static_files.rs:42). */
const FRAME_CSP = "sandbox allow-scripts allow-popups allow-downloads; frame-ancestors 'self'";
/** Stored files other than PDFs (files.rs:226-228). */
const FILE_CSP = "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'";

/** The content type the server gives a static file by its extension (static_files.rs:47-83). */
const STATIC_TYPES: Record<string, string> = {
  html: "text/html;charset=utf-8",
  htm: "text/html;charset=utf-8",
  js: "text/javascript;charset=utf-8",
  mjs: "text/javascript;charset=utf-8",
  cjs: "text/javascript;charset=utf-8",
  ts: "text/javascript;charset=utf-8",
  tsx: "text/javascript;charset=utf-8",
  jsx: "text/javascript;charset=utf-8",
  css: "text/css;charset=utf-8",
  json: "application/json;charset=utf-8",
  map: "application/json;charset=utf-8",
  txt: "text/plain;charset=utf-8",
  svg: "image/svg+xml",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  avif: "image/avif",
  ico: "image/x-icon",
  bmp: "image/x-ms-bmp",
  woff: "font/woff",
  woff2: "font/woff2",
  ttf: "font/ttf",
  otf: "font/otf",
  eot: "application/vnd.ms-fontobject",
  md: "text/markdown",
  xml: "application/xml",
  pdf: "application/pdf",
  wasm: "application/wasm",
  webmanifest: "application/manifest+json",
  mp4: "video/mp4",
  webm: "video/webm",
  mp3: "audio/mpeg",
  wav: "audio/x-wav",
  ogg: "audio/ogg",
  zip: "application/zip",
  csv: "text/csv",
  yaml: "text/yaml",
  yml: "text/yaml",
  toml: "application/toml",
};

/** The policy: every kind of answer the server gives. */
export const KINDS = {
  /** The API's envelope, success or error (http.rs:164-169). Cookies ride on a handler's answer only (app.rs:163-166). */
  json: {
    where: "src/server/src/http.rs:164 (json_response), cookies app.rs:163",
    required: { "content-type": "application/json;charset=utf-8", "cache-control": "no-store", ...NOSNIFF },
    cookies: ["session"],
  },
  /**
   * An error answered by `fail` after the handler failed (app.rs:179-190): the envelope, without the
   * cookies the handler queued.
   */
  "json-error": {
    where: "src/server/src/app.rs:179 (handle_api), http.rs:164",
    required: { "content-type": "application/json;charset=utf-8", "cache-control": "no-store", ...NOSNIFF },
  },
  /** A stored file or image (files.rs:212-260; routes/files.rs:168-196). */
  file: {
    where: "src/server/src/files.rs:212 (serve_object)",
    required: {
      // The type stored with the file, whatever it is (routes/files.rs:169).
      "content-type": /./,
      "content-disposition": /^(inline|attachment); filename="[\x20-\x7e]*"; filename\*=UTF-8''\S*$/,
      ...NOSNIFF,
      "accept-ranges": "bytes",
      etag: /^".+"$/,
    },
    optional: { "content-range": RANGE },
    cookies: ["session"],
  },
  /** One page exported as Markdown or HTML (export.rs:448-457). */
  "export-page": {
    where: "src/server/src/export.rs:448 (export_pages)",
    required: {
      "content-type": /^text\/(markdown|html); charset=utf-8$/,
      "content-disposition": disposition("attachment"),
      ...NOSNIFF,
      "content-security-policy": "sandbox",
      "cache-control": "no-store",
    },
    cookies: ["session"],
  },
  /** Pages exported as a zip archive, streamed (export.rs:477-485). */
  "export-zip": {
    where: "src/server/src/export.rs:477 (export_pages)",
    required: { "content-type": "application/zip", "content-disposition": disposition("attachment"), ...NOSNIFF, "cache-control": "no-store" },
    cookies: ["session"],
  },
  /**
   * A base exported as CSV, streamed (routes/bases.rs:1051-1058).
   * KNOWN SERVER GAP: the only answer of a route without `X-Content-Type-Options: nosniff`; every other
   * answer the server writes carries it. Left as the server sends it (the suite does not change the
   * server); the day it is added, move it to `required` here.
   */
  "export-csv": {
    where: "src/server/src/routes/bases.rs:1051 (export_csv)",
    required: { "content-type": "text/csv; charset=utf-8", "content-disposition": disposition("attachment"), "cache-control": "no-store" },
    cookies: ["session"],
  },
  /**
   * The single sign-on redirects (routes/sso.rs:26-28): an empty body, so no content type and no
   * `nosniff`; the login cookie on the way out and back, the session cookie once signed in.
   */
  redirect: {
    where: "src/server/src/routes/sso.rs:26 (redirect), mcp/oauth.rs (redirect)",
    required: { location: /^\S+$/, "cache-control": "no-store" },
    cookies: ["session", "__Host-login", "__Host-mcp-consent"],
  },
  /**
   * The MCP connector's JSON answers: OAuth discovery, registration, tokens and errors (mcp/oauth.rs,
   * `json_answer`), and the JSON-RPC endpoint (mcp/server.rs, `rpc`). Plain `application/json`, as MCP
   * clients and OAuth libraries expect; `Allow` on a 405, a challenge on a 401 or, for a tool that
   * writes called with access that only reads, a 403.
   */
  "mcp-json": {
    where: "src/server/src/mcp/oauth.rs (json_answer), mcp/server.rs (rpc)",
    required: { "content-type": "application/json", "cache-control": "no-store", ...NOSNIFF },
    optional: { allow: /^(POST|GET|GET, POST)$/, "www-authenticate": /^(Bearer|Basic) .+$/ },
  },
  /** A JSON-RPC notification taken (mcp/server.rs): no body, no headers of its own. */
  "mcp-accepted": {
    where: "src/server/src/mcp/server.rs (answer)",
    required: {},
  },
  /**
   * The connector's consent page and its error pages (mcp/oauth.rs, `html`), on `/oauth/authorize` and,
   * for a single sign-on that cannot finish a consent, on `/api/auth/callback`, which clears the cookies of
   * that sign-in.
   */
  "mcp-page": {
    where: "src/server/src/mcp/oauth.rs (html)",
    required: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "no-store",
      ...NOSNIFF,
      "referrer-policy": "same-origin",
      "content-security-policy": CONSENT_CSP,
    },
    cookies: ["__Host-login", "__Host-mcp-consent"],
  },
  /** The realtime socket's handshake (realtime/ws.rs:81-85), seen only through `rawRequest`: `connect` cannot see it. */
  upgrade: {
    where: "src/server/src/realtime/ws.rs:81 (upgrade)",
    // hyper adds its own `Connection: close` beside the server's when the request asked to close.
    required: { upgrade: "websocket", connection: /^Upgrade(, close)?$/, "sec-websocket-accept": /^[A-Za-z0-9+/]{27}=$/ },
  },
  /** A body declared larger than the server takes, refused before routing (app.rs:200-202, http.rs:186-188). */
  "too-large": {
    where: "src/server/src/app.rs:200 (handle), http.rs:186 (text_response)",
    required: { "content-type": "text/plain;charset=utf-8" },
  },
  /** Static paths the server cannot answer with a file: bad method, undecodable path, missing file (static_files.rs:131-156). */
  "static-refusal": {
    where: "src/server/src/static_files.rs:131 (serve_static), http.rs:186 (text_response)",
    required: { "content-type": "text/plain;charset=utf-8" },
  },
  /** A file of the built web app other than an HTML page (static_files.rs:143-150, 109-128). */
  "static-file": {
    where: "src/server/src/static_files.rs:143 (serve_static), 109 (file_response)",
    required: { "content-type": /./, ...NOSNIFF, "cache-control": /./ },
    optional: { "content-range": RANGE },
  },
  /** An HTML page of the built web app, and the app shell every other path falls back to (static_files.rs:13-18, 146-159). */
  "static-html": {
    where: "src/server/src/static_files.rs:13 (HTML_HEADERS), 146, 156",
    required: {
      "content-type": "text/html; charset=utf-8",
      "cache-control": "no-cache",
      ...NOSNIFF,
      "referrer-policy": "same-origin",
      "content-security-policy": /./,
    },
    optional: { "content-range": RANGE },
  },
} satisfies Record<string, Kind>;

export type KindName = keyof typeof KINDS;

const lower = (headers: Answer["headers"], setCookies: string[] | undefined) => {
  const out = new Map<string, string>();
  let cookies = setCookies ?? [];
  if (headers instanceof Headers) {
    headers.forEach((value, name) => {
      if (name !== "set-cookie") out.set(name, value);
    });
    cookies = headers.getSetCookie();
  } else {
    for (const [name, value] of Object.entries(headers)) if (name.toLowerCase() !== "set-cookie") out.set(name.toLowerCase(), value);
  }
  return { headers: out, cookies };
};

const isApi = (path: string) => path === "/api" || path.startsWith("/api/");

/** The path as the server reads it (`target` in app.rs:96-108): dot segments resolved, no query. */
const pathOf = (target: string) => {
  try {
    return new URL(`http://localhost${target.startsWith("/") ? "" : "/"}${target}`).pathname;
  } catch {
    return target.split("?")[0]!;
  }
};

/** The file a static path names, as `normalize` in static_files.rs:86-98 reads it: decoded, empty and dot segments dropped. */
const staticFile = (path: string) => {
  let decoded = path;
  try {
    decoded = decodeURIComponent(path);
  } catch {}
  const segments: string[] = [];
  for (const segment of decoded.split("/")) {
    if (segment === "" || segment === ".") continue;
    if (segment === "..") segments.pop();
    else segments.push(segment);
  }
  return { decoded, segments, name: segments.at(-1) ?? "" };
};

/** The MCP connector's paths, as `is_mcp_path` in mcp/mod.rs matches them: any case, one trailing slash. */
const MCP_PATHS = new Set([
  "/.well-known/oauth-protected-resource",
  "/.well-known/oauth-protected-resource/mcp",
  "/.well-known/oauth-authorization-server",
  "/oauth/register",
  "/oauth/authorize",
  "/oauth/token",
  "/mcp",
]);
const isMcp = (path: string) => {
  const lower = path.toLowerCase();
  return MCP_PATHS.has(lower.length > 1 && lower.endsWith("/") ? lower.slice(0, -1) : lower);
};

const routeOf = (path: string) => path.slice("/api".length).split("/").filter(Boolean);

/** Which kind of answer this is: decided by what was asked and the status, then held to the kind's headers. */
export const kindOf = (answer: Answer, headers: Map<string, string>): KindName | null => {
  const path = pathOf(answer.path);
  const type = headers.get("content-type") ?? "";
  const method = answer.method.toUpperCase();
  const get = method === "GET" || method === "HEAD";
  if (answer.status === 101) return "upgrade";
  if (answer.status === 413 && type.startsWith("text/plain")) return "too-large";
  if (isMcp(path)) {
    if (answer.status === 302) return "redirect";
    if (answer.status === 202 && method === "POST") return "mcp-accepted";
    if (type === "text/html; charset=utf-8") return "mcp-page";
    if (type === "application/json") return "mcp-json";
    // A failure the handler did not answer itself goes out as the API's envelope (app.rs, handle_mcp).
    return type === "application/json;charset=utf-8" && answer.status >= 400 ? "json-error" : null;
  }
  if (!isApi(path)) {
    if (answer.status === 200 || answer.status === 206) return type === "text/html; charset=utf-8" ? "static-html" : "static-file";
    return [400, 404, 405].includes(answer.status) ? "static-refusal" : null;
  }
  const route = routeOf(path);
  if (get && route.length === 3 && route[0] === "files" && [200, 206, 304, 416].includes(answer.status)) return "file";
  if (get && route.length === 2 && route[0] === "images" && [200, 206, 304, 416].includes(answer.status)) return "file";
  if (get && answer.status === 302 && route[0] === "auth" && (route[1] === "login" || route[1] === "callback") && route.length === 2) return "redirect";
  // A connector's single sign-on that cannot finish its consent (mcp/oauth.rs, `sso_callback`).
  if (get && route.length === 2 && route[0] === "auth" && route[1] === "callback" && type === "text/html; charset=utf-8") return "mcp-page";
  if (type.startsWith("application/json")) return answer.status >= 400 ? "json-error" : "json";
  if (get && answer.status === 200 && route.length === 3 && route[2] === "export" && (route[0] === "pages" || route[0] === "spaces")) {
    return type === "application/zip" ? "export-zip" : "export-page";
  }
  if (get && answer.status === 200 && route.length === 3 && route[0] === "bases" && route[2] === "export.csv") return "export-csv";
  return null;
};

const matches = (value: string, rule: Value) => (typeof rule === "string" ? value === rule : rule.test(value));

/** The cookie rules (auth.rs:48-58, auth_client.rs:59-64 and 432, routes/sso.rs:19, mcp/oauth.rs `consent_cookie`). */
const cookieProblem = (cookie: string, allowed: readonly string[], appUrl: string | undefined): string | null => {
  const name = cookie.slice(0, Math.max(0, cookie.indexOf("=")));
  if (!allowed.includes(name)) return `sets a cookie this answer does not set: ${cookie}`;
  if (name === "session") {
    // `Secure` exactly when APP_URL is https (config.rs:118).
    const secure = appUrl === undefined ? "(; Secure)?" : appUrl.startsWith("https://") ? "; Secure" : "";
    const set = new RegExp(`^session=[A-Za-z0-9_-]{43}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000${secure}$`);
    const cleared = new RegExp(`^session=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0${secure}$`);
    return set.test(cookie) || cleared.test(cookie) ? null : `the session cookie has other attributes: ${cookie}`;
  }
  if (name === "__Host-mcp-consent") {
    const held = /^__Host-mcp-consent=consent\.[0-9a-f-]{36}\.[A-Za-z0-9_-]{43}; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=300$/;
    const cleared = /^__Host-mcp-consent=; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=0$/;
    return held.test(cookie) || cleared.test(cookie) ? null : `the connector consent cookie has other attributes: ${cookie}`;
  }
  const set = /^__Host-login=[A-Za-z0-9_-]+; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=300$/;
  const cleared = /^__Host-login=; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=0$/;
  return set.test(cookie) || cleared.test(cookie) ? null : `the login cookie has other attributes: ${cookie}`;
};

/** Rules that depend on more than the kind: which cache policy, which CSP, which content type. */
const refine = (kind: KindName, answer: Answer, headers: Map<string, string>): Record<string, Value> => {
  const path = pathOf(answer.path);
  const type = headers.get("content-type") ?? "";
  if (kind === "file") {
    const image = routeOf(path)[0] === "images";
    return {
      // routes/files.rs:174 and 195.
      "cache-control": image ? "public, max-age=31536000, immutable" : "private, no-cache",
      // Images carry no modification time (routes/files.rs:195).
      ...(image ? {} : { "last-modified": HTTP_DATE }),
      // A PDF is shown by the browser's viewer, which a sandbox would break (files.rs:226).
      ...(type === "application/pdf" ? {} : { "content-security-policy": FILE_CSP }),
      ...([206, 416].includes(answer.status) ? { "content-range": RANGE } : {}),
    };
  }
  if (kind === "static-file") {
    const { decoded, name } = staticFile(path);
    const extension = /\.([^.]+)$/.exec(name)?.[1]?.toLowerCase() ?? "";
    return {
      "content-type": STATIC_TYPES[extension] ?? "application/octet-stream",
      // Hashed assets are cached for good, everything else is revalidated (static_files.rs:144).
      "cache-control": decoded.startsWith("/assets/") ? "public, max-age=31536000, immutable" : "no-cache",
      ...(answer.status === 206 ? { "content-range": RANGE } : {}),
    };
  }
  if (kind === "static-html") {
    const { segments, name } = staticFile(path);
    // Pages other than the root index.html run sandboxed (static_files.rs:148); the app shell does not, nor
    // the fallback to it, which a path naming no file gets (so an .html path may carry either).
    const page = name.endsWith(".html") && !(segments.length === 1 && name === "index.html");
    return {
      "content-security-policy": page ? new RegExp(`^(${FRAME_CSP.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")}|${APP_CSP.source.slice(1, -1)})$`) : APP_CSP,
      ...(answer.status === 206 ? { "content-range": RANGE } : {}),
    };
  }
  return {};
};

/** What is wrong with an answer, by the policy; empty when nothing is. */
export const check = (answer: Answer): string[] => {
  const { headers, cookies } = lower(answer.headers, answer.setCookies);
  const kind = kindOf(answer, headers);
  if (!kind) return [`an answer of no kind the header policy knows (${answer.status}, content-type ${headers.get("content-type") ?? "none"})`];
  const spec: Kind = KINDS[kind];
  const required: Record<string, Value> = { ...spec.required, ...refine(kind, answer, headers) };
  const optional: Record<string, Value> = { ...spec.optional };
  // The server's `if-none-match` answer is the 200's headers on a 304 (files.rs:232-235).
  if (kind === "file" && answer.status === 304) delete required["content-range"];
  if (kind === "file" && answer.status !== 206 && answer.status !== 416) delete optional["content-range"];
  const problems: string[] = [];
  for (const [name, rule] of Object.entries(required)) {
    const value = headers.get(name);
    if (value === undefined) problems.push(`${kind}: missing ${name}`);
    else if (!matches(value, rule)) problems.push(`${kind}: ${name} is ${JSON.stringify(value)}, not ${rule instanceof RegExp ? rule : JSON.stringify(rule)}`);
  }
  for (const [name, value] of headers) {
    if (name in required) continue;
    if (name in optional) {
      if (!matches(value, optional[name]!)) problems.push(`${kind}: ${name} is ${JSON.stringify(value)}`);
      continue;
    }
    if (TRANSPORT.has(name)) continue;
    problems.push(`${kind}: a header the policy does not know: ${name}: ${value}`);
  }
  for (const cookie of cookies) {
    const problem = cookieProblem(cookie, spec.cookies ?? [], answer.appUrl);
    if (problem) problems.push(`${kind}: ${problem}`);
  }
  return problems.map((problem) => `${answer.method} ${answer.path} → ${answer.status}: ${problem} [${spec.where}]`);
};
