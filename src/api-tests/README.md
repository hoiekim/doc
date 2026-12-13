# The API suite

`src/api-tests` tests the server (`src/server`) from the outside: it starts the built binary as a process of
its own on an empty database and talks to it over HTTP and WebSocket only, with stand-ins for the services the
server calls (an SMTP server, an S3 store, an OpenID Connect provider, a Discord webhook, the monitor's event
API). Nothing here imports server code.

```sh
TEST_DATABASE_URL=database://doc:doc@127.0.0.1:5454 bun run test:api   # builds the server first
bun test src/api-tests/mail.test.ts                                   # one file, against target/release/doc-server
```

Run `bun test` from the repository root: `bunfig.toml` there loads `harness/preload.ts`, which fails tests on
the contract violations described below. `startServer` refuses to start a server without it. The database at
`TEST_DATABASE_URL` is wiped: `startServer` drops every table in it before starting the server.
`API_TEST_BINARY` runs another build of the server; `API_TEST_SKIP_SLOW=1` leaves out the `*.slow.test.ts`
files; `API_TEST_ECHO_LOGS=1` prints what the server logs.

## How an answer is checked

Three things check what the server does, and a test passes only when all three are satisfied.

### 1. The test's own assertions: whole answers

A test compares the whole answer with a literal, `expect(res.body).toEqual({ data: { … } })`, not a few fields
of it: a field the server stops sending, or starts sending, fails the test. Values a test cannot know are
matchers inside the literal (`expect.stringMatching(ISO)`, `expect.any(String)`), not a reason to leave the field
out. A behaviour that looks unintended but is observable is pinned as well, marked `// Accident:`.

### 2. The header guard: every answer against the header policy

Every answer a test receives is held to the server's header policy, `harness/header-policy.ts`. Its table
(`KINDS`) lists each kind of answer the server gives: the JSON envelope, stored files and images, page and zip
exports, the CSV export, the sign-in redirects, the realtime socket's handshake, the 413 refusal, the web app's
files and its HTML pages, the plain-text refusals of paths outside `/api` it cannot serve, and the MCP
connector's JSON answers, consent pages and redirects. For each it
gives the headers the answer carries and their values (content type, `X-Content-Type-Options`,
`Cache-Control`, `Content-Security-Policy`, `Referrer-Policy`, ranges, ETags), which cookies it may set and with
which attributes, and where in `src/server/src` the server sets them. An answer fails when:

- a header its kind carries is missing or has another value;
- it carries **any header the table does not list for its kind**, unless the header is one of the transport
  headers hyper writes itself (`TRANSPORT`: `date`, `content-length`, `transfer-encoding` for a body of unknown
  length, `connection`). Nothing else is allowed: hyper writes no `Server` or `Keep-Alive` header, so neither is
  on the list, and a header the server starts sending fails every test that receives it until the table says
  which answers carry it;
- it sets a cookie its kind does not set, or the session or login cookie with other attributes (the session
  cookie is `Secure` exactly when `APP_URL` is https);
- it is of no kind the table knows.

The answers checked are those read through `Client` (`fetch`, `raw`, `get`, `post`, `upload`…), the two
`rawRequest` helpers (`harness/raw-http.ts`, `harness/admin.ts`), the health poll that tells `startServer` the
server is ready, and anything a test fetches itself, which goes through `checkedFetch` (or `guardResponse` for a
`Response` it already holds). A problem is thrown from the request, and also recorded, so that it fails the test
even when the test catches the error (see "Contract violations" below).

Answers left unchecked, on purpose:

- **The WebSocket handshake that `connect` (`harness/ws.ts`) makes.** Bun's `WebSocket` does not show the
  101 answer's headers. The handshake is checked once, over a raw socket, in `realtime.test.ts` ("the handshake is
  answered 101 with the upgrade's own headers"), with the `upgrade` kind of the table.
- **The health poll's answers before the server is ready** (refused connections, answers other than 200 while it
  starts). The first 200 is checked.
- **A request a test marks itself**, with `{ outsideHeaderPolicy: "<why>" }` as the last argument of
  `Client.fetch`, `Client.raw`, `rawRequest` (`harness/raw-http.ts`) or `checkedFetch`, for a test about an
  answer the policy does not describe. No test needs one today; keep it that way unless the reason is written
  next to it.

The table is read from the server, and one entry is marked `KNOWN SERVER GAP`: the base CSV export is the only
answer of a route without `X-Content-Type-Options: nosniff`. It is kept as the server sends it, since the suite
does not change the server.

### 3. Strict fakes: every request the server sends out

The stand-ins for outside services refuse what the real service refuses, and do it the way the real service
does, so a server that would fail against the real thing fails here too:

| Fake | Rules (see the type in the file for each one's answer and source) |
|---|---|
| `harness/oidc.ts` (`OidcRule`) | RFC 6749, 7636 and 7009: only the endpoints the discovery document names, each with its method; token and revocation requests as forms, no parameter twice, HTTP Basic client authentication with the right credentials and nothing besides; `grant_type` present and supported; `code`, `redirect_uri` and a well-formed `code_verifier` for a code, `refresh_token` for a refresh, `token` for a revocation. A used or unknown code, a verifier or redirect URI that does not match, an unknown refresh token stay ordinary `invalid_grant` answers. |
| `harness/s3.ts` | Path-style addressing of the bucket, Signature Version 4 (credential scope, `x-amz-date` within 15 minutes, `x-amz-content-sha256`, every `x-amz-*` header signed, the signature itself, the payload's hash), `Content-Length` on every body and no chunked transfer encoding, valid part numbers, parts of at least 5 MiB but the last, part lists in order with matching ETags. Each under its S3 error code. `NoSuchKey`, `NoSuchUpload`, `InvalidRange` and `failNext` are not violations. |
| `harness/smtp.ts`, `harness/tls-smtp.ts` (`SmtpRule`, one dialog for both) | What a standard SMTP server enforces in the commands it is sent (RFC 5321, 4954, 3207): line lengths, known commands, `EHLO` with a name, commands in order, `MAIL FROM:` / `RCPT TO:` / `DATA` / `QUIT` syntax, parameters only of announced extensions, `AUTH` only when announced and only with an announced mechanism (PLAIN and LOGIN here), base64 responses, the fake's credentials when it has some (and no mail before `AUTH` then), `STARTTLS` only when announced. |
| `harness/webhook.ts` (`WebhookRule`) | Discord's Execute Webhook: POST to the webhook's address, a JSON body, not an empty message, embeds and `allowed_mentions` within Discord's limits. |
| `harness/monitor.ts` (`MonitorRule`) | The monitor's event API: POST to the events address with a bearer token, a JSON body of at most 64 KiB, one event or a list of 1 to 50, each with a `kind`, `severity` and `title` of the shapes it takes, a `threshold`, if any, that it reads (`">0"`, or `">N/<window>"`), `fields` of at most 20 plain values, and no `notify`, which it no longer reads. A token it does not know is an ordinary 401. |

A request that breaks a rule gets the real service's answer for it and is recorded as a contract violation. The
server may cope with that answer (retry, log, carry on) and the test's own assertions may still pass: the
violation fails the test all the same.

A test that is about such a request (a wrong client secret, a mail server that does not offer `AUTH`) says so
first: `idp.expectViolation("client-credentials")`, `smtp.expectViolation("AUTH not offered")`,
`s3.expectViolation("SignatureDoesNotMatch", 3)`, `hook.expectViolation("form")`. Expected violations are not
reported; an expected one that does not happen fails the test.

`mail.test.ts` expects one rule for a server gap it records: with a user name the server sends `AUTH PLAIN`
even to a mail server that announced no `AUTH`, or did not list PLAIN (`KNOWN SERVER GAP`, `src/server/src/smtp.rs`).

### Contract violations

`harness/contract.ts` collects header-policy problems and fake violations as they happen. `harness/preload.ts`,
loaded before every test file by `bunfig.toml`, fails the test that leaves any behind (a global `afterEach`),
and fails the file for any noticed after its last test (`afterAll`). The message lists each violation with the
rule and where the server makes the answer, or what the fake refused and why.

## Adding to the checks

**A new route** gets tests that assert its whole answer (see 1). Its answers are checked by the header guard
already; when it is a new kind of answer (a new content type, a header no kind carries), the guard fails until
the table has it.

**A header rule** is a change to `KINDS` in `harness/header-policy.ts`, made together with the server change
that makes it true, never to quiet a failing test: add the header to the kind's `required` (every answer of the
kind carries it) or `optional`, or add a kind and say in `kindOf` which answers are of it. Point `where` at the
server code that sets it. A header the HTTP stack adds on its own goes in `TRANSPORT`, with a comment saying why.
A server gap stays visible: mark it `KNOWN SERVER GAP` with what it lacks, rather than leaving the header out
silently.

**A fake rule** belongs in the fake of the service the server calls, for a rule the real service enforces:
cite where it says so (the RFC section or the service's documentation), answer as the service answers, report it
with `reportViolation(source, rule, detail)` from `harness/contract.ts`, and add the rule's name to the fake's
rule type and to its doc comment. Rules that depend on what the service holds (an object that is not there, a
used code) are ordinary answers, not violations. A new outside service gets a fake of its own that does the same.
