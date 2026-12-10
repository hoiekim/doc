/**
 * The harness of the API suite. The suite talks to the server (`src/server`),
 * which it starts as a separate process, over HTTP and WebSocket only:
 *
 *   bun run test:api      # builds the server (cargo build --release), then runs bun test src/api-tests
 *
 * Tests may read and arrange state in the database directly (`server.db`, `select`),
 * but never import the server's own code.
 */
export { Client, uniqueIp, type ApiResponse, type ClientOptions } from "./client";
export { checkedFetch, guardResponse, HeaderPolicyError, type GuardOptions } from "./contract";
export { database, databaseUrl, doc, plain, resetDatabase, select, selectOne, startServer, STATIC_FILES, until, untilAfter, type StartOptions, type TestServer } from "./server";
export { startFakeSmtp, type FakeSmtp, type FakeSmtpOptions, type ReceivedMail } from "./smtp";
export { connect, type ConnectOptions, type Message, type Socket } from "./ws";
