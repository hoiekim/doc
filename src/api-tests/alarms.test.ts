import net from "node:net";
import { afterEach, beforeAll, describe, expect, test } from "bun:test";
import { connect, databaseUrl, startServer, until, type Client, type TestServer } from "./harness";
import { apiError } from "./harness/errors";
import { ISO, errorEntry } from "./harness/logs";
import { startFakeMonitor, type FakeMonitor } from "./harness/monitor";
import { sameSessionOn } from "./harness/realtime";
import { startFakeWebhook, type FakeWebhook } from "./harness/webhook";

/**
 * Alarms: every error log line is pushed to the monitor's event API in
 * `MONITOR_EVENTS_URL` when it and `MONITOR_EVENTS_TOKEN` are set, and posted
 * to the Discord webhook in `DISCORD_ALARM_WEBHOOK`, at most once a minute for
 * each message, when they are not or the monitor can't take it; and
 * `POST /client-error`, where the web app reports the errors it did not
 * handle, which are logged at error level and so sent on too.
 *
 * Each test starts its own server, so the once-a-minute limits start empty.
 */

const servers: TestServer[] = [];
const hooks: FakeWebhook[] = [];
const monitors: FakeMonitor[] = [];
const stops: (() => Promise<void>)[] = [];
let owner: Client;
let ownerId: string;

beforeAll(async () => {
  const first = await startServer();
  const setup = await first.setupOwner();
  owner = setup.owner;
  ownerId = setup.user.id;
  await first.close();
});

afterEach(async () => {
  await Promise.all(servers.splice(0).map((server) => server.close()));
  await Promise.all(hooks.splice(0).map((hook) => hook.stop()));
  await Promise.all(monitors.splice(0).map((monitor) => monitor.stop()));
  await Promise.all(stops.splice(0).map((stop) => stop()));
});

const start = async (env: Record<string, string | undefined> = {}) => {
  const server = await startServer({ keepDatabase: true, env });
  servers.push(server);
  return server;
};

const webhook = () => {
  const hook = startFakeWebhook();
  hooks.push(hook);
  return hook;
};

const monitor = () => {
  const events = startFakeMonitor();
  monitors.push(events);
  return events;
};

/** A monitor that can't be reached: it closes each connection at once, and counts them. */
const hangingUp = () => {
  let connections = 0;
  const listener = Bun.listen({
    hostname: "127.0.0.1",
    port: 0,
    socket: {
      open(socket) {
        connections++;
        socket.end();
      },
      data() {},
    },
  });
  stops.push(async () => listener.stop(true));
  return { url: `http://127.0.0.1:${listener.port}/events`, connections: () => connections };
};

/** The settings that push alarms to `events`. */
const pushingTo = (events: FakeMonitor) => ({ MONITOR_EVENTS_URL: events.url, MONITOR_EVENTS_TOKEN: events.token });

const report = { message: "TypeError: x is undefined", url: "/s/general/p/notes-abc", stack: "TypeError: x is undefined\n    at render (app.js:1:2)" };

const errorLines = (t: TestServer) => t.logEntries().filter((entry) => entry.level === "error");

/** Waits a moment for posts that should not come. */
const settle = () => Bun.sleep(300);

describe("POST /client-error", () => {
  test("logs the report at error level and posts it to the webhook", async () => {
    const hook = webhook();
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url });
    const res = await sameSessionOn(t, owner).post("/client-error", report);
    expect(res.status).toBe(200);
    expect(res.body).toEqual({ data: {} });
    expect(errorLines(t)).toEqual([
      { t: expect.stringMatching(ISO), level: "error", msg: "client error", ...report, userId: ownerId },
    ]);
    expect(await hook.waitFor(1)).toEqual([
      {
        contentType: expect.stringMatching(/^application\/json/),
        body: {
          allowed_mentions: { parse: [] },
          embeds: [
            {
              title: "doc: client error",
              description: `\`\`\`\nmessage: TypeError: x is undefined\nurl: /s/general/p/notes-abc\nstack: TypeError: x is undefined\n    at render (app.js:1:2)\nuserId: ${ownerId}\n\`\`\``,
              color: 0xed4245,
              timestamp: expect.stringMatching(ISO),
            },
          ],
        },
      },
    ]);
  });

  test("takes a message alone, trimmed; the stack is kept as sent", async () => {
    const t = await start();
    const client = sameSessionOn(t, owner);
    expect((await client.post("/client-error", { message: "  boom  " })).status).toBe(200);
    expect((await client.post("/client-error", { message: "boom", stack: "  at a\n" })).status).toBe(200);
    expect(errorLines(t)).toEqual([
      { t: expect.stringMatching(ISO), level: "error", msg: "client error", message: "boom", userId: ownerId },
      { t: expect.stringMatching(ISO), level: "error", msg: "client error", message: "boom", stack: "  at a\n", userId: ownerId },
    ]);
  });

  test("refuses a report without a session, or with a missing or overlong field", async () => {
    const t = await start();
    expect((await t.client().post("/client-error", report)).body).toEqual(apiError("unauthorized", "Sign in required"));
    const client = sameSessionOn(t, owner);
    const refused = async (body: Record<string, unknown>) => {
      const res = await client.post("/client-error", body);
      expect(res.status).toBe(400);
      return res.body;
    };
    expect(await refused({})).toEqual(apiError("invalid_input", "message must be a string"));
    expect(await refused({ message: "  " })).toEqual(apiError("invalid_input", "message is required"));
    expect(await refused({ message: "é".repeat(1001) })).toEqual(apiError("invalid_input", "message must be at most 1000 characters"));
    expect(await refused({ message: "boom", url: "/".repeat(1001) })).toEqual(apiError("invalid_input", "url must be at most 1000 characters"));
    expect(await refused({ message: "boom", stack: "x".repeat(4001) })).toEqual(apiError("invalid_input", "stack must be at most 4000 characters"));
    expect(await refused({ message: "boom", stack: 1 })).toEqual(apiError("invalid_input", "stack must be a string"));
    expect((await client.post("/client-error", { message: "é".repeat(1000), url: "/".repeat(1000), stack: "x".repeat(4000) })).status).toBe(200);
    expect(errorLines(t)).toHaveLength(1);
  });

  test("takes ten reports a minute from one address", async () => {
    const t = await start();
    const client = sameSessionOn(t, owner);
    for (let i = 0; i < 10; i++) expect((await client.post("/client-error", { message: `boom ${i}` })).status).toBe(200);
    expect((await client.post("/client-error", { message: "boom 10" })).body).toEqual(
      apiError("rate_limited", "Too many attempts. Try again in a minute."),
    );
    // Another address has its own count.
    expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom 11" })).status).toBe(200);
  });
});

describe("the webhook", () => {
  test("gets each message once a minute, while other messages still go out", async () => {
    const hook = webhook();
    // Nothing listens on port 1, so every invitation mail fails and logs an error.
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url, SMTP_PORT: "1" });
    const client = sameSessionOn(t, owner);
    expect((await client.post("/client-error", { message: "first" })).status).toBe(200);
    expect((await client.post("/client-error", { message: "second" })).status).toBe(200);
    expect((await client.post("/invitations", { emails: ["invited@example.com"], role: "member" })).status).toBe(200);
    const failure = await until(() => t.logEntries().find((entry) => entry.msg === "mail delivery failed"));
    expect(errorEntry(failure)).toEqual({ t: expect.stringMatching(ISO), level: "error", msg: "mail delivery failed", subject: "Owner invited you to Acme", attempt: 1 });
    await hook.waitFor(2);
    await settle();
    expect(hook.posts.map((post) => post.body.embeds[0].title)).toEqual(["doc: client error", "doc: mail delivery failed"]);
    expect(hook.posts[0]!.body.embeds[0].description).toBe(`\`\`\`\nmessage: first\nuserId: ${ownerId}\n\`\`\``);
    expect(hook.posts[1]!.body.embeds[0].description).toMatch(/^```\nsubject: Owner invited you to Acme\nattempt: 1\nerror: .+\n```$/s);
  });

  test("cuts a long description to 4000 characters, counted as code points", async () => {
    const hook = webhook();
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url });
    const long = { message: "m".repeat(1000), url: "/".repeat(1000), stack: "😀".repeat(4000) };
    expect((await sameSessionOn(t, owner).post("/client-error", long)).status).toBe(200);
    const [post] = await hook.waitFor(1);
    expect(post!.body.embeds[0].description).toBe(
      `\`\`\`\nmessage: ${"m".repeat(1000)}\nurl: ${"/".repeat(1000)}\nstack: ${"😀".repeat(1976)}…\n\`\`\``,
    );
  });

  test("keeps reported text inside the code block", async () => {
    const hook = webhook();
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url });
    const stack = "a\n```\n[Sign in again](https://example.com)\n````";
    expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom", stack })).status).toBe(200);
    const [post] = await hook.waitFor(1);
    expect(post!.body.embeds[0].description).toBe(
      `\`\`\`\nmessage: boom\nstack: a\n\`\u200b\`\u200b\`\n[Sign in again](https://example.com)\n\`\u200b\`\u200b\`\u200b\`\nuserId: ${ownerId}\n\`\`\``,
    );
  });

  test("a webhook that refuses or can't be reached is logged as a warning, not as another error", async () => {
    const hook = webhook();
    hook.status = 500;
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url });
    expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom" })).status).toBe(200);
    const warning = await until(() => t.logEntries().find((entry) => entry.msg === "sending an alarm failed"));
    expect(warning).toEqual({ t: expect.stringMatching(ISO), level: "warn", msg: "sending an alarm failed", alarm: "client error", error: "the webhook answered 500" });
    expect(errorLines(t)).toHaveLength(1);

    const unreachable = await start({ DISCORD_ALARM_WEBHOOK: "http://127.0.0.1:1/hook" });
    expect((await sameSessionOn(unreachable, owner).post("/client-error", { message: "boom" })).status).toBe(200);
    const { error, ...rest } = await until(() => unreachable.logEntries().find((entry) => entry.msg === "sending an alarm failed"));
    expect(rest).toEqual({ t: expect.stringMatching(ISO), level: "warn", msg: "sending an alarm failed", alarm: "client error" });
    expect(typeof error).toBe("string");
    expect(error).not.toBe("");
  });

  test("nothing is posted without DISCORD_ALARM_WEBHOOK", async () => {
    const t = await start({ DISCORD_ALARM_WEBHOOK: undefined });
    expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom" })).status).toBe(200);
    await settle();
    expect(t.logEntries().filter((entry) => entry.level !== "info")).toEqual([
      { t: expect.stringMatching(ISO), level: "error", msg: "client error", message: "boom", userId: ownerId },
    ]);
  });
});

describe("the monitor", () => {
  const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;

  const warnings = (t: TestServer) => t.logEntries().filter((entry) => entry.level === "warn");

  /**
   * The event of a `client error` line with these fields: alarmed on every time, and with no `notify`, which
   * the monitor refuses (`toEqual` fails on a key this does not list).
   */
  const clientErrorEvent = (fields: Record<string, unknown>) => ({
    id: expect.stringMatching(UUID),
    kind: "log.error",
    severity: "error",
    threshold: ">0",
    title: "client error",
    key: "client error",
    fields: { ...fields, userId: ownerId },
  });

  /** The webhook's post for a `client error` line with this message, as it is without the monitor. */
  const clientErrorPost = (message: string) => ({
    contentType: expect.stringMatching(/^application\/json/),
    body: {
      allowed_mentions: { parse: [] },
      embeds: [
        {
          title: "doc: client error",
          description: `\`\`\`\nmessage: ${message}\nuserId: ${ownerId}\n\`\`\``,
          color: 0xed4245,
          timestamp: expect.stringMatching(ISO),
        },
      ],
    },
  });

  test("gets every error line as an event, with the app's token, and the webhook gets none", async () => {
    const hook = webhook();
    const events = monitor();
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url, ...pushingTo(events) });
    const client = sameSessionOn(t, owner);
    expect((await client.post("/client-error", report)).status).toBe(200);
    expect((await client.post("/client-error", { message: "second" })).status).toBe(200);
    // The same message twice, which the webhook would take once a minute: the monitor gets both.
    expect(await events.waitForEvents(2)).toEqual([clientErrorEvent(report), clientErrorEvent({ message: "second" })]);
    expect(events.events[0].id).not.toBe(events.events[1].id);
    for (const push of events.pushes) {
      expect(push).toEqual({ at: expect.any(Number), authorization: `Bearer ${events.token}`, contentType: "application/json", body: expect.any(Array) });
    }
    await settle();
    expect(hook.posts).toEqual([]);
    expect(warnings(t)).toEqual([]);
    expect(errorLines(t)).toHaveLength(2);
  });

  test("a value longer than an event's field holds goes in the event's detail, whole", async () => {
    const events = monitor();
    const t = await start(pushingTo(events));
    const stack = "x".repeat(501);
    expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom", stack })).status).toBe(200);
    expect(await events.waitForEvents(1)).toEqual([{ ...clientErrorEvent({ message: "boom" }), detail: `stack: ${stack}` }]);
  });

  test("a monitor that can't be reached: after one retry the webhook gets the alarm, and the failure is a warning", async () => {
    const hook = webhook();
    const unreachable = hangingUp();
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url, MONITOR_EVENTS_URL: unreachable.url, MONITOR_EVENTS_TOKEN: "monitor-token" });
    expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom" })).status).toBe(200);
    expect(await hook.waitFor(1)).toEqual([clientErrorPost("boom")]);
    expect(unreachable.connections()).toBe(2);
    expect(warnings(t).map(errorEntry)).toEqual([{ t: expect.stringMatching(ISO), level: "warn", msg: "pushing alarms to the monitor failed" }]);
    expect(errorLines(t)).toHaveLength(1);
    expect(t.logs.join("\n")).not.toContain("monitor-token");
  }, 15_000);

  test("a monitor that refuses the push (404, 401): no retry, the webhook gets the alarm within its limits, one warning a minute", async () => {
    for (const refusal of [404, 401]) {
      const hook = webhook();
      const events = monitor();
      if (refusal === 404) events.status = 404;
      const t = await start({
        DISCORD_ALARM_WEBHOOK: hook.url,
        MONITOR_EVENTS_URL: events.url,
        // A token the monitor does not know.
        MONITOR_EVENTS_TOKEN: refusal === 401 ? "another-token" : events.token,
      });
      const client = sameSessionOn(t, owner);
      expect((await client.post("/client-error", { message: "first" })).status).toBe(200);
      await hook.waitFor(1);
      expect((await client.post("/client-error", { message: "second" })).status).toBe(200);
      await events.waitFor(2);
      await settle();
      expect(events.pushes).toHaveLength(2);
      expect(events.events).toEqual([]);
      // The same message again within the minute: the webhook's limit holds it back, as without the monitor.
      expect(hook.posts).toEqual([clientErrorPost("first")]);
      expect(warnings(t)).toEqual([
        {
          t: expect.stringMatching(ISO),
          level: "warn",
          msg: "pushing alarms to the monitor failed",
          error: refusal === 404 ? "the monitor answered 404: Not found" : "the monitor answered 401: Unauthorized",
        },
      ]);
      expect(errorLines(t)).toHaveLength(2);
    }
  }, 15_000);

  test("a 5xx is retried once, a second later and with the same ids, then the webhook gets the alarm", async () => {
    // A 503 is the monitor over the app's limits, telling it to post its alarms itself: its Retry-After is not waited for.
    for (const [status, error] of [
      [500, "the monitor answered 500: the monitor failed"],
      [503, "the monitor answered 503: over the rate limit of 120 events a minute: post its alarms yourself"],
    ] as const) {
      const hook = webhook();
      const events = monitor();
      events.status = status;
      events.retryAfter = "3600";
      const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url, ...pushingTo(events) });
      expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom" })).status).toBe(200);
      expect(await hook.waitFor(1)).toEqual([clientErrorPost("boom")]);
      await settle();
      expect(events.pushes).toHaveLength(2);
      const [first, retry] = events.pushes;
      expect(first!.body).toEqual([clientErrorEvent({ message: "boom" })]);
      expect(retry!.body).toEqual(first!.body);
      expect(retry!.at - first!.at).toBeGreaterThanOrEqual(900);
      expect(retry!.at - first!.at).toBeLessThan(3000);
      expect(warnings(t)).toEqual([{ t: expect.stringMatching(ISO), level: "warn", msg: "pushing alarms to the monitor failed", error }]);
    }
  }, 15_000);

  test("after a 429 nothing is pushed until its Retry-After has passed, and alarms, all with threshold >0, go to the webhook meanwhile", async () => {
    const hook = webhook();
    const events = monitor();
    // The monitor answers 429 only to a push with no event whose threshold is ">0" (an older one to any push over the limit).
    events.status = 429;
    events.retryAfter = "2";
    // Nothing listens on port 1, so an invitation mail fails and logs an error.
    const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url, SMTP_PORT: "1", ...pushingTo(events) });
    const client = sameSessionOn(t, owner);
    expect((await client.post("/client-error", { message: "refused" })).status).toBe(200);
    const [refused] = await events.waitFor(1);
    expect(await hook.waitFor(1)).toEqual([clientErrorPost("refused")]);
    events.status = 202;
    // Held back from the monitor: one goes to the webhook, the other is a message the webhook took a moment ago.
    expect((await client.post("/invitations", { emails: ["invited@example.com"], role: "member" })).status).toBe(200);
    await hook.waitFor(2);
    expect((await client.post("/client-error", { message: "held back" })).status).toBe(200);
    await settle();
    expect(events.pushes).toHaveLength(1);
    expect(hook.posts.map((post) => post.body.embeds[0].title)).toEqual(["doc: client error", "doc: mail delivery failed"]);
    await Bun.sleep(refused!.at + 2200 - Date.now());
    expect((await client.post("/client-error", { message: "after" })).status).toBe(200);
    expect(await events.waitForEvents(1)).toEqual([clientErrorEvent({ message: "after" })]);
    await settle();
    expect(events.pushes).toHaveLength(2);
    expect(hook.posts).toHaveLength(2);
    expect(warnings(t)).toEqual([
      { t: expect.stringMatching(ISO), level: "warn", msg: "pushing alarms to the monitor failed", error: "the monitor answered 429: over the rate limit of 120 events a minute" },
    ]);
    expect(errorLines(t).map((line) => line.msg)).toEqual(["client error", "mail delivery failed", "client error", "client error"]);
  }, 15_000);

  test("with only one of the two settings, alarms go to the webhook alone, as without the monitor", async () => {
    const events = monitor();
    for (const settings of [{ MONITOR_EVENTS_URL: events.url }, { MONITOR_EVENTS_TOKEN: events.token }, { MONITOR_EVENTS_URL: events.url, MONITOR_EVENTS_TOKEN: "" }]) {
      const hook = webhook();
      const t = await start({ DISCORD_ALARM_WEBHOOK: hook.url, ...settings });
      expect((await sameSessionOn(t, owner).post("/client-error", { message: "boom" })).status).toBe(200);
      expect(await hook.waitFor(1)).toEqual([clientErrorPost("boom")]);
      await settle();
      expect(warnings(t)).toEqual([]);
    }
    expect(events.pushes).toEqual([]);
  }, 15_000);

  test("the fake monitor refuses an event with notify, or with a threshold the monitor does not read", async () => {
    const events = monitor();
    const push = async (event: Record<string, unknown>): Promise<Record<string, unknown>> => {
      const res = await fetch(events.url, {
        method: "POST",
        headers: { Authorization: `Bearer ${events.token}`, "Content-Type": "application/json" },
        body: JSON.stringify([{ kind: "log.error", severity: "error", title: "boom", ...event }]),
      });
      return { ...event, status: res.status, body: await res.json() };
    };
    const refused = (event: Record<string, unknown>, error: string) => ({ ...event, status: 400, body: { error } });
    const notifyGone = 'notify is no longer read: send threshold ">0" to alarm on every event';
    const unread = [">5", "0", ">", " >0", ">-1/1h", ">1/1.5h", ">1/1w", ">12345678/1h", ">100001/1h", ">1/0s", ">1/8d", ">1/169h"];
    events.expectViolation("event", 5 + unread.length);
    expect(await push({ notify: true })).toEqual(refused({ notify: true }, notifyGone));
    // In a list, the event is named, as for any field the monitor refuses; it reads `notify` after the title.
    const pushList = async (second: Record<string, unknown>) => {
      const res = await fetch(events.url, {
        method: "POST",
        headers: { Authorization: `Bearer ${events.token}`, "Content-Type": "application/json" },
        body: JSON.stringify([{ kind: "log.error", severity: "error", title: "boom" }, { kind: "log.error", severity: "error", ...second }]),
      });
      return [res.status, await res.json()];
    };
    expect(await pushList({ title: "boom", notify: true })).toEqual([400, { error: `event 1: ${notifyGone}` }]);
    expect(await pushList({ notify: true })).toEqual([400, { error: "event 1: title is required" }]);
    expect(await push({ notify: false, threshold: ">0" })).toEqual(refused({ notify: false, threshold: ">0" }, notifyGone));
    expect(await push({ threshold: 0 })).toEqual(refused({ threshold: 0 }, "threshold must be a string"));
    for (const threshold of unread) {
      expect(await push({ threshold })).toEqual(refused({ threshold }, 'threshold must be ">0", or ">N/<window>" with N at most 100000 and a window of 1s to 7d'));
    }
    const read = [">0", ">0/1h", ">20/1h", ">100000/7d", ">1/1s", ">1/604800s", ">1/10080m", ">1/168h"];
    for (const threshold of read) expect(await push({ threshold })).toEqual({ threshold, status: 202, body: { accepted: 1, duplicates: 0 } });
    expect(events.events.map((event) => event.threshold)).toEqual(read);
  });

  test("the server refuses to start with a MONITOR_EVENTS_URL that is not an http or https URL", async () => {
    const server = await startServer({ env: { MONITOR_EVENTS_URL: "monitor.example.com/events", MONITOR_EVENTS_TOKEN: "monitor-token" }, keepDatabase: true, expectExit: true });
    servers.push(server);
    const code = await Promise.race([server.exited, Bun.sleep(10_000).then(() => "still running" as const)]);
    expect(code).toBe(1);
    expect(server.logEntries()).toEqual([
      {
        t: expect.stringMatching(ISO),
        level: "error",
        msg: "invalid configuration, not starting",
        problems: ["MONITOR_EVENTS_URL must be an http or https URL, without a query or fragment"],
      },
    ]);
  });
});

/**
 * A TCP proxy in front of the test database that can drop live connections and
 * refuse new ones while closed, simulating a brief database restart without
 * stopping the shared test database.
 */
const databaseProxy = async () => {
  const parsed = new URL(databaseUrl.replace(/^database:\/\//, "http://"));
  const targetHost = parsed.hostname;
  const targetPort = Number(parsed.port || 5454);
  const sockets = new Set<net.Socket>();
  let open = true;
  const server = net.createServer((client) => {
    if (!open) {
      client.destroy();
      return;
    }
    const upstream = net.createConnection({ host: targetHost, port: targetPort });
    sockets.add(client);
    sockets.add(upstream);
    const drop = () => {
      sockets.delete(client);
      sockets.delete(upstream);
      client.destroy();
      upstream.destroy();
    };
    client.on("error", drop).on("close", drop);
    upstream.on("error", drop).on("close", drop);
    client.pipe(upstream);
    upstream.pipe(client);
  });
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => resolve());
  });
  const { port } = server.address() as net.AddressInfo;
  parsed.hostname = "127.0.0.1";
  parsed.port = String(port);
  const url = parsed.toString().replace(/^http:\/\//, "database://").replace(/\/$/, "");
  const close = () => {
    open = false;
    for (const socket of sockets) socket.destroy();
    sockets.clear();
  };
  const reopen = () => {
    open = true;
  };
  stops.push(
    () =>
      new Promise<void>((resolve) => {
        close();
        server.close(() => resolve());
      }),
  );
  return { url, close, reopen };
};

describe("GET /health", () => {
  test("answers 503 with a warning and no alarm when the database drops, and recovers once it returns", async () => {
    const proxy = await databaseProxy();
    const events = monitor();
    const hook = webhook();
    const t = await start({ DATABASE_URL: proxy.url, DISCORD_ALARM_WEBHOOK: hook.url, ...pushingTo(events) });
    // Wait until this copy leads realtime so a single renewal tick during the outage warns instead of alarming.
    await until(() => t.logEntries().some((entry) => entry.msg === "leading realtime"), 5000, "the server to lead realtime");
    expect((await t.client().get("/health")).status).toBe(200);

    let failed: Awaited<ReturnType<Client["get"]>>;
    let setupFailed: Awaited<ReturnType<Client["get"]>>;
    proxy.close();
    try {
      failed = await t.client().get("/health");
      setupFailed = await t.client().get("/setup");
    } finally {
      proxy.reopen();
    }

    expect(failed.status).toBe(503);
    expect(failed.body).toEqual(apiError("unavailable", "The database is unreachable"));
    const warn = await until(() => t.logEntries().find((entry) => entry.msg === "health check failed"), 3000, "the health warning");
    expect(errorEntry(warn)).toEqual({ t: expect.stringMatching(ISO), level: "warn", msg: "health check failed" });
    expect(warn.error).toContain("connection to the database lost");

    // Another endpoint hitting the same outage still answers 500 and alarms, proving alarms stay live.
    expect(setupFailed.status).toBe(500);
    expect(setupFailed.body).toEqual(apiError("internal_error", "Something went wrong"));
    const [alarm] = await events.waitForEvents(1);
    await settle();
    expect(events.events).toHaveLength(1);
    expect(alarm).toMatchObject({
      kind: "log.error",
      severity: "error",
      threshold: ">0",
      title: "request failed",
      key: "request failed",
      fields: { method: "GET", path: "/api/setup", error: expect.stringContaining("connection to the database lost") },
    });
    expect(errorLines(t).map((line) => ({ msg: line.msg, path: line.path }))).toEqual([{ msg: "request failed", path: "/api/setup" }]);
    expect(hook.posts).toEqual([]);

    const recovered = await t.client().get("/health");
    expect(recovered.status).toBe(200);
    expect(recovered.body).toEqual({ data: { ok: true } });
  }, 15_000);
});

describe.skipIf(process.env.API_TEST_SKIP_SLOW === "1")("periodic socket session checks", () => {
  test("warns without alarming on a single transient database drop and escalates on a second consecutive failure", async () => {
    const proxy = await databaseProxy();
    const events = monitor();
    const hook = webhook();
    const t = await start({ DATABASE_URL: proxy.url, DISCORD_ALARM_WEBHOOK: hook.url, ...pushingTo(events) });
    await until(() => t.logEntries().some((entry) => entry.msg === "leading realtime"), 5000, "the server to lead realtime");
    const startedAt = new Date(t.logEntries().find((entry) => entry.msg === "server started")!.t).getTime();
    const ws = await connect(sameSessionOn(t, owner));
    stops.push(async () => ws.ws.close());

    const sessionFailures = () => t.logEntries().filter((entry) => entry.msg === "checking socket sessions failed");
    const sessionAlarms = () => events.events.filter((event) => event.title === "checking socket sessions failed");

    // First 60 s tick during a brief database drop: logs a warning and pushes no alarm.
    await Bun.sleep(Math.max(0, startedAt + 58_500 - Date.now()));
    proxy.close();
    try {
      await until(() => sessionFailures().length >= 1, 5000, "the first session check failure");
    } finally {
      proxy.reopen();
    }
    const first = sessionFailures()[0]!;
    expect(errorEntry(first)).toEqual({ t: expect.stringMatching(ISO), level: "warn", msg: "checking socket sessions failed" });
    expect(first.error).toContain("connection to the database lost");
    await settle();
    expect(sessionAlarms()).toEqual([]);

    // Keep the socket active past the 120 s idle timeout and confirm it stayed open.
    ws.send({ t: "ping" });
    expect(await ws.nextOf("pong")).toEqual({ t: "pong" });

    // Second consecutive 60 s tick failing: escalates to error and pushes an alarm.
    const firstAt = new Date(first.t).getTime();
    await Bun.sleep(Math.max(0, firstAt + 58_500 - Date.now()));
    proxy.close();
    try {
      await until(() => sessionFailures().length >= 2, 5000, "the second session check failure");
    } finally {
      proxy.reopen();
    }
    const second = sessionFailures()[1]!;
    expect(errorEntry(second)).toEqual({ t: expect.stringMatching(ISO), level: "error", msg: "checking socket sessions failed" });
    expect(second.error).toContain("connection to the database lost");
    const alarm = await until(() => sessionAlarms()[0], 3000, "the session check alarm");
    expect(alarm).toMatchObject({
      kind: "log.error",
      severity: "error",
      threshold: ">0",
      title: "checking socket sessions failed",
      key: "checking socket sessions failed",
      fields: { error: expect.stringContaining("connection to the database lost") },
    });
    expect(hook.posts).toEqual([]);
  }, 150_000);
});
