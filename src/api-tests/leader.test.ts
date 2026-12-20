import { ColumnDef, Delete, Insert, TableDef, Type, Update, col, hours, now } from "@hoie/database-client";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { connect, doc, startServer, until, type Client, type TestServer } from "./harness";
import { ISO, errorEntry } from "./harness/logs";
import {
  createPage,
  hold,
  insertText,
  join,
  leads,
  leaseRows,
  sameSessionOn,
  sendSteps,
  storedPage,
  untilLeading,
  type PageRef,
} from "./harness/realtime";

/**
 * Two copies of the server on one database, as during a rolling deploy. One of
 * them leads realtime: it holds a lease (the single row of `realtime_leader`),
 * and only it keeps sockets open and replaces page content. The tests run in
 * order and hand the lead from copy to copy.
 */

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const NOT_LEADER = { error: { code: "not_leader", message: "Another copy of the server runs realtime; try again" } };

let first: TestServer;
let second: TestServer;
let third: TestServer | null = null;
let owner: Client;
let onSecond: Client;
let spaceId: string;
let page: PageRef;

const msgs = (server: TestServer) => server.logEntries().map((e) => e.msg);

beforeAll(async () => {
  first = await startServer();
  ({ owner, spaceId } = await first.setupOwner());
  page = await createPage(owner, spaceId, doc("hello"));
  second = await startServer({ keepDatabase: true });
  onSecond = sameSessionOn(second, owner);
});

afterAll(async () => {
  await Promise.all([first.close(), second.close(), third?.close()]);
});

describe("two copies of the server, one after the other leading realtime", () => {
  test("the copy that started first holds the lease, and renews it", async () => {
    const [lease, ...others] = await leaseRows(first.db);
    expect(others).toEqual([]);
    expect(lease).toEqual({ id: 1, holder: expect.stringMatching(UUID), expires_at: expect.any(Date), remaining_ms: expect.any(Number) });
    // A lease runs ten seconds from when it was last renewed, every three seconds.
    expect(lease!.remaining_ms).toBeGreaterThan(6000);
    expect(lease!.remaining_ms).toBeLessThanOrEqual(10_000);
    expect(msgs(first)).toContain("leading realtime");
    expect(msgs(second)).not.toContain("leading realtime");
    expect(msgs(second)).toContain("server started");

    const renewed = await until(async () => {
      const [now] = await leaseRows(first.db);
      return now && now.expires_at.getTime() > lease!.expires_at.getTime() ? now : null;
    }, 6000);
    expect(renewed.holder).toBe(lease!.holder);
    expect(renewed.expires_at.getTime() - lease!.expires_at.getTime()).toBeLessThan(4500);
    expect(renewed.remaining_ms).toBeGreaterThan(9000);
  }, 15_000);

  test("one failed renewal warns while the lease holds, a second escalates to error, and recovery resets it", async () => {
    const editor = await connect(owner);
    const failures = (server: TestServer) => server.logEntries().filter((e) => e.msg === "claiming the realtime lease failed");
    const restoreLease = async (saved: Awaited<ReturnType<typeof leaseRows>>[number] | undefined) => {
      await first.db.createTableIfNotExists(
        new TableDef("realtime_leader")
          .column(new ColumnDef("id", Type.Int).default(1))
          .column(new ColumnDef("holder", Type.Text))
          .column(new ColumnDef("expires_at", Type.Timestamp))
          .primaryKey(["id"])
          .check("realtime_leader_id_check", col("id").eq(1)),
      );
      if (saved) {
        await first.db.insert(
          Insert.into("realtime_leader").set("id", 1).set("holder", saved.holder).set("expires_at", saved.expires_at).onConflictDoNothing(),
        );
      }
    };

    // Start right after a fresh renewal so two 3-second ticks fit inside the 10-second lease.
    const [initial] = await leaseRows(first.db);
    const before =
      initial && initial.remaining_ms > 8500
        ? initial
        : await until(async () => {
            const [row] = await leaseRows(first.db);
            return row && (!initial || row.expires_at.getTime() > initial.expires_at.getTime()) ? row : null;
          }, 6000);
    await first.db.dropTable("realtime_leader");
    try {
      await until(() => failures(first).length >= 2 && failures(second).length >= 1, 9000, "two leader renewals and a standby poll to fail");
    } finally {
      await restoreLease(before);
    }
    const firstFailures = failures(first);
    expect(firstFailures[0]!.error).toContain("realtime_leader");
    expect(errorEntry(firstFailures[0])).toEqual({ t: expect.stringMatching(ISO), level: "warn", msg: "claiming the realtime lease failed" });
    expect(firstFailures[1]!.error).toContain("realtime_leader");
    expect(errorEntry(firstFailures[1])).toEqual({ t: expect.stringMatching(ISO), level: "error", msg: "claiming the realtime lease failed" });
    // The standby holds no lease, so its very first failure escalates to error.
    const secondFailures = failures(second);
    expect(secondFailures[0]!.error).toContain("realtime_leader");
    expect(errorEntry(secondFailures[0])).toEqual({ t: expect.stringMatching(ISO), level: "error", msg: "claiming the realtime lease failed" });
    // The leader kept its lease through both ticks: nothing changed for its sockets.
    editor.send({ t: "ping" });
    expect(await editor.nextOf("pong")).toEqual({ t: "pong" });
    expect(msgs(first)).not.toContain("no longer leading realtime");
    expect(msgs(second)).not.toContain("leading realtime");

    // A successful renewal resets the failure counter, so the next single failure warns again.
    const recovered = await until(async () => {
      const [row] = await leaseRows(first.db);
      return row && row.expires_at.getTime() > before.expires_at.getTime() ? row : null;
    }, 6000);
    const priorCount = failures(first).length;
    await first.db.dropTable("realtime_leader");
    try {
      await until(() => failures(first).length >= priorCount + 1, 6000, "a renewal after recovery to fail");
    } finally {
      await restoreLease(recovered);
    }
    expect(errorEntry(failures(first)[priorCount])).toEqual({
      t: expect.stringMatching(ISO),
      level: "warn",
      msg: "claiming the realtime lease failed",
    });
    await editor.close();
  }, 30_000);

  test("the other copy closes sockets with 1013 as soon as they open", async () => {
    expect(await leads(owner)).toBe(true);
    const socket = await connect(onSecond);
    socket.send({ t: "ping" });
    socket.send({ t: "join", pageId: page.id, version: 0 });
    expect(await socket.closed).toEqual({ code: 1013, reason: "not the realtime leader" });
    expect(socket.inbox).toEqual([]);
    // Without a session it is refused as on any copy.
    await expect(connect(second.client())).rejects.toThrow();
  });

  test("the other copy serves the rest of the API, but does not replace page content", async () => {
    const read = await onSecond.get(`/pages/${page.slugId}`);
    expect(read.status).toBe(200);
    expect(read.body.data.page.content).toEqual(doc("hello"));
    const created = await onSecond.post("/pages", { spaceId, title: "Made on the other copy", content: doc("there") });
    expect(created.status).toBe(200);
    expect((await owner.get(`/pages/${created.body.data.page.id}`)).body.data.page.content).toEqual(doc("there"));

    const refused = await onSecond.post(`/pages/${page.id}/content`, { content: doc("imported") });
    expect(refused.status).toBe(503);
    expect(refused.body).toEqual(NOT_LEADER as never);
    expect(refused.headers.get("cache-control")).toBe("no-store");
    // The request is checked as on the leader before that.
    expect((await second.client().post(`/pages/${page.id}/content`, { content: doc("x") })).status).toBe(401);
    expect((await onSecond.post("/pages/00000000-0000-4000-8000-000000000000/content", { content: doc("x") })).status).toBe(404);
    const invalid = await onSecond.post(`/pages/${page.id}/content`, { content: { type: "paragraph" } });
    expect(invalid.status).toBe(400);
    expect(invalid.body).toEqual({ error: { code: "invalid_input", message: "content must be a doc node" } } as never);
    expect(await storedPage(first.db, page.id)).toMatchObject({ doc_version: 0, content: doc("hello") });

    const taken = await owner.post(`/pages/${page.id}/content`, { content: doc("imported") });
    expect(taken.status).toBe(200);
    expect(taken.body.data.page.docVersion).toBe(1);
  });

  test("a leader told to stop saves what it holds, gives up the lease, and the other copy takes over within about a second", async () => {
    const [before] = await leaseRows(first.db);
    const editor = await connect(owner);
    await join(editor, page.id, 1, "a");
    expect((await sendSteps(editor, page.id, 1, [insertText(9, "!")])).version).toBe(2);

    // The database's write lock is held, so the leader's last save has to wait. Until it is through, the lease is not given up.
    const unlock = await hold(first.db);
    let exitCode: number;
    try {
      const stopping = first.stop("SIGTERM");
      expect(await editor.closed).toEqual({ code: 1001, reason: "server shutting down" });
      await Bun.sleep(250);
      // The stopping copy takes no new sockets, and the other does not lead yet.
      expect(await leads(owner)).toBe(false);
      expect(await leads(onSecond)).toBe(false);
      expect((await leaseRows(first.db)).map((row) => row.holder)).toEqual([before!.holder]);
      expect((await storedPage(first.db, page.id))!.doc_version).toBe(1);
      await unlock();
      exitCode = await stopping;
    } finally {
      await unlock();
    }
    expect(exitCode).toBe(0);
    expect(await storedPage(first.db, page.id)).toMatchObject({ doc_version: 2, content: doc("imported!") });

    expect(await untilLeading(onSecond, 4000)).toBeLessThan(3000);
    const [after, ...others] = await leaseRows(second.db);
    expect(others).toEqual([]);
    expect(after!.holder).toMatch(UUID);
    expect(after!.holder).not.toBe(before!.holder);
    expect(msgs(second)).toContain("leading realtime");
    expect(first.logEntries().find((e) => e.msg === "shutting down")).toMatchObject({ level: "info", signal: "SIGTERM" });

    // The new leader loads the page as it was saved: the editor is current.
    const again = await connect(onSecond);
    expect(await join(again, page.id, 2, "a")).toEqual({ t: "joined", pageId: page.id, version: 2, readOnly: false });
    expect((await sendSteps(again, page.id, 2, [insertText(10, "?")])).version).toBe(3);
    await again.close();
    const replaced = await onSecond.post(`/pages/${page.id}/content`, { content: doc("on the second copy") });
    expect(replaced.status).toBe(200);
    expect(replaced.body.data.page.docVersion).toBe(4);
  }, 20_000);

  test("a leader whose lease is taken closes its sockets with 1013, and leads again once the lease is free", async () => {
    const editor = await connect(onSecond);
    await join(editor, page.id, 4);
    await second.db.update(Update.table("realtime_leader").whole().set("holder", "someone else").set("expires_at", now().add(hours(1))));
    // The editor sends nothing: it is turned away at the next renewal, not at its next message.
    const closed = await Promise.race([editor.closed, Bun.sleep(6000).then(() => "still open")]);
    expect(closed).toEqual({ code: 1013, reason: "not the realtime leader" });
    expect(await leads(onSecond)).toBe(false);
    const refused = await onSecond.post(`/pages/${page.id}/content`, { content: doc("x") });
    expect(refused.status).toBe(503);
    expect(refused.body).toEqual(NOT_LEADER as never);
    expect(second.logEntries().filter((e) => e.msg === "no longer leading realtime")).toEqual([
      { t: expect.any(String), level: "info", msg: "no longer leading realtime" },
    ]);
    // The row is left alone while someone else holds it.
    expect((await leaseRows(second.db)).map((row) => row.holder)).toEqual(["someone else"]);

    await second.db.delete(Delete.from("realtime_leader").whole());
    expect(await untilLeading(onSecond, 4000)).toBeLessThan(3000);
    expect(msgs(second).filter((m) => m === "leading realtime")).toHaveLength(2);
  }, 20_000);

  test("when a leader dies without stopping, the other copy takes over once its lease has run out", async () => {
    third = await startServer({ keepDatabase: true });
    const onThird = sameSessionOn(third, owner);
    expect(await leads(onThird)).toBe(false);
    const [lease] = await leaseRows(second.db);
    await second.stop("SIGKILL");
    // Nobody gave the lease up: it runs for what is left of its ten seconds.
    expect((await leaseRows(third.db)).map((row) => row.holder)).toEqual([lease!.holder]);
    expect(await leads(onThird)).toBe(false);
    const took = await untilLeading(onThird, 14_000);
    expect(took).toBeGreaterThan(4000);
    expect(took).toBeLessThan(12_500);
    const [after] = await leaseRows(third.db);
    expect(after!.holder).not.toBe(lease!.holder);
    // It took the lease when the old one had expired, not before.
    expect(after!.expires_at.getTime() - lease!.expires_at.getTime()).toBeGreaterThan(9000);
    expect(await storedPage(third.db, page.id)).toMatchObject({ doc_version: 4, content: doc("on the second copy") });
  }, 30_000);

  test("a renewal still running when the leader stops does not bring the lease back", async () => {
    // Hold the database write lock long enough for the leader's 3-second renewal to start and block on it.
    const unlock = await hold(third!.db);
    try {
      await Bun.sleep(3500);
      const stopping = third!.stop("SIGTERM");
      await Bun.sleep(250);
      await unlock();
      expect(await stopping).toBe(0);
      expect(await leaseRows(third!.db)).toEqual([]);
    } finally {
      await unlock();
    }
  }, 20_000);
});
