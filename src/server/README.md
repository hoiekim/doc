# The server

`src/server` is the whole backend: the HTTP API (`docs/api.md`), the WebSocket collaboration, the database (it
declares its schema in `src/schema.rs` and applies it idempotently on start), files on disk or in S3, and the
built web app, which it serves from `build/client`.

```sh
cargo build --release -p doc-server        # or: bun run build-server
bun run build-client                       # the web app, served from build/client
./target/release/doc-server                # or: bun run start
```

The binary reads its settings from the environment only (`.env.example` lists them). It does not load a `.env`
file: export it first (`set -a; . ./.env; set +a`), or it starts on the defaults.

`Dockerfile` builds the image with this server; it is the image CD publishes and deploys. The binary is about
14 MB and idles at about 3 MiB of memory.

## How it is kept the same

What the server answers is in many places defined by what JavaScript does, so the code goes through `src/jsutil.rs`
instead of the nearest Rust equivalent: string lengths and cuts in UTF-16 units, `String(x)` and `Number(x)`,
number formatting, `JSON.stringify` (key order included), `Date.parse`, and half surrogate pairs (carried in
private-use code points, see `jsutil.rs`). Documents stay JSON trees (`serde_json::Value`), never typed structs, so
unknown keys survive as they do in the web app's TypeScript.

Two sets of tests hold it to that behaviour:

- **The API suite, `src/api-tests`** (Bun test files). It starts the server as a process of its own on an empty
  database and talks to it only as a client would: HTTP, WebSocket, the database, the files on disk, and
  stand-ins for an SMTP server, an S3 store, an OpenID Connect provider, a Discord webhook and the monitor's
  event API that refuse what the real services refuse. Nothing in it imports server code and expected values are literals. Every answer is
  also held to the server's header policy (`src/api-tests/harness/header-policy.ts`), so a header the server
  drops or starts sending fails a test; `src/api-tests/README.md` explains the checks:

  ```sh
  TEST_DATABASE_URL=database://doc:doc@127.0.0.1:5454 bun run test:api   # builds the server first
  ```

  `API_TEST_SKIP_SLOW=1` leaves out the files that wait a minute for a timer; `API_TEST_ECHO_LOGS=1` prints
  what the server under test logs. A behaviour that looks unintended but is observable is pinned too, marked
  `// Accident:` in the test.

- **Fixtures for the ported logic, `tests/`**. `tests/fixtures/gen-*.ts` run the web app's own TypeScript in
  `src/client/common` (schema, text, HTML and Markdown, formulas, base cells, dates, numbers, ordering keys), over
  tables and seeded random inputs and write what it answers to JSON; `cargo test -p doc-server`
  (`bun run test:server`) compares the Rust ports with it. Regenerate a fixture with
  `bun src/server/tests/fixtures/gen-<name>.ts` after changing the TypeScript. `auth-client.json` holds what
  the OpenID Connect client must answer and send in each scenario; it has no generator and is edited by hand.

A change to the web app's logic that the server ports is made in `src/client/common` and in its port here; a
change to the API is pinned in `src/api-tests`.

## Layout

| Rust | What |
|---|---|
| `src/main.rs`, `src/app.rs`, `src/http.rs` | the process, every request's start, and HTTP (hyper 1 with a router of its own) |
| `src/db.rs`, `src/schema.rs` | the hoie-database client pool, row decoding, transactions, and declarative schema |
| `src/routes/*.rs`, `src/*.rs` | the routes, one module per area of `docs/api.md`, and what they share |
| `src/realtime/*.rs` | sockets, page sessions, the leader lease |
| `src/common/**` | ports of the web app's `src/client/common/**` (the parts the server uses) |
| `src/auth_client.rs` | the OpenID Connect client |
| `src/storage_s3.rs` | the S3 driver (Signature Version 4, multipart uploads) |

## Limits

Deliberate, small, and none reachable by the web client in normal use:

- An edit that would nest the document more than 46 levels deep is refused, which is the limit for a document
  that arrives whole (keeping stored documents within hoie-database's 100-level JSON nesting limit).
- An edit that would cut a surrogate pair in half is refused as invalid.
- JSON nested more than 512 levels deep is refused as malformed.
- A number too large for a double (`1e400`) is read as the text `"Infinity"`, which converts like the number
  it is in JavaScript; inside a document it is stored as that text.
- The private-use code points U+10D800 to U+10DFFF stand for half surrogate pairs and are treated as such.
- S3: a failed request is not retried, and an upload that passes the size limit is aborted.
- A multipart upload sent without a `Content-Length` is refused with 413 as soon as it has passed the size of
  a form.
- A socket whose client has stopped reading is closed once 16 MiB wait to be written to it. The close
  (1008) waits behind what is queued, so a client that reads again within about ten seconds receives it;
  otherwise the connection is dropped, and what was queued for it with it.
- A stopping server refuses new connections at once.
- The MCP connector's Markdown (`src/common/editor/markdown_parse.rs`) is refused past 50,000 characters, 64
  levels of nesting, 50 million units of scanning (about a second), 3,000 nodes and marks built or 8 MB of
  lines copied for blocks inside blocks. A conversion then stays under about 12 MB (`tests/markdown_memory.rs`)
  and a whole write, route included, peaks under 32 MiB of the server's memory. After many writes the server
  holds under 96 MiB: about 35 idle and the rest what the writing thread's allocator keeps for the next write.
  With six of the largest pages open in an editor (each session holds its document and its recent steps) and an
  editor on each catching up at once, it stays under 120 MiB with Latin text
  (`src/api-tests/mcp-write-memory.test.ts`); text in three-byte scripts such as Chinese or Japanese adds a few
  MiB, because an open page's up to 1 MiB of recent steps, kept as text for editors that fall behind and sent as
  kept, is counted in UTF-16 units. Writes take turns, from
  conversion until the route has answered, on one thread of their own, so each reuses the memory the last one
  freed; at most three wait, and a call past those is refused as busy. A tag named after a property every JavaScript object has
  (`<constructor>`, `<__proto__>`) is text, where the original puts a value the editor cannot hold among the
  marks.
- Letters, case and normalization come from the Unicode tables of the Rust standard library and crates, the
  fixtures' from Bun's JavaScriptCore; they agree up to Unicode 16.0 (`tests/text.rs` lists what differs after
  it). That is why `rust-toolchain.toml` pins the toolchain: a newer standard library knows case pairs the
  pinned Bun does not, and `cargo test` fails on it until both move.

`tests/*.rs` name the few further edge cases of the ported logic where the port knowingly answers differently
from the TypeScript (each with its reason).
