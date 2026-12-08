// Unit and DB-backed tests for the PostgreSQL → hoie-database migration
// helpers. Unit tests need no database; DB-backed copy/idempotency tests run
// inside a rolled-back transaction when TEST_DATABASE_URL is set and the schema
// is present.

import { Client, Delete, Query, Timestamp, Uuid } from "@hoie/database-client";
import { afterAll, describe, expect, test } from "bun:test";
import {
  LIVE_TABLES,
  type PgQuerySource,
  migrateFromPostgres,
  toBool,
  toInt,
  toJson,
  toOptionalJson,
  toOptionalString,
  toOptionalTimestamp,
  toOptionalUuid,
  toTextArray,
  toTimestamp,
  toUuid,
  toUuidArray,
  verifyRowCounts,
} from "./migrate-from-postgres";

const testDbUrl = process.env.TEST_DATABASE_URL;
const describeDb = testDbUrl ? describe : describe.skip;
const sharedDb = testDbUrl ? Client.lazy(testDbUrl) : (null as unknown as Client);
afterAll(() => {
  sharedDb?.close();
});

describe("LIVE_TABLES", () => {
  test("lists all 25 tables in topological FK order", () => {
    expect(LIVE_TABLES).toHaveLength(25);
    expect(LIVE_TABLES.indexOf("users")).toBeLessThan(LIVE_TABLES.indexOf("sessions"));
    expect(LIVE_TABLES.indexOf("users")).toBeLessThan(LIVE_TABLES.indexOf("user_tokens"));
    expect(LIVE_TABLES.indexOf("groups")).toBeLessThan(LIVE_TABLES.indexOf("group_members"));
    expect(LIVE_TABLES.indexOf("spaces")).toBeLessThan(LIVE_TABLES.indexOf("workspace"));
    expect(LIVE_TABLES.indexOf("spaces")).toBeLessThan(LIVE_TABLES.indexOf("space_members"));
    expect(LIVE_TABLES.indexOf("spaces")).toBeLessThan(LIVE_TABLES.indexOf("pages"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("page_versions"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("comments"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("files"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("shares"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("favorites"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("watchers"));
    expect(LIVE_TABLES.indexOf("labels")).toBeLessThan(LIVE_TABLES.indexOf("page_labels"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("page_links"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("synced_blocks"));
    expect(LIVE_TABLES.indexOf("comments")).toBeLessThan(LIVE_TABLES.indexOf("notifications"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("base_properties"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("base_rows"));
    expect(LIVE_TABLES.indexOf("pages")).toBeLessThan(LIVE_TABLES.indexOf("base_views"));
  });
});

describe("toTimestamp / toOptionalTimestamp", () => {
  test("preserves full microsecond precision from RFC 3339 and Postgres UTC strings", () => {
    const ts = toTimestamp("2026-03-05T10:20:30.123456Z");
    expect(ts).toBeInstanceOf(Timestamp);
    expect(ts.toISOString()).toBe("2026-03-05T10:20:30.123456Z");

    const withOffset = toTimestamp("2026-03-05 12:20:30.000789+02:00");
    expect(withOffset.toISOString()).toBe("2026-03-05T10:20:30.000789Z");

    const shortFrac = toTimestamp("2026-03-05T10:20:30.5Z");
    expect(shortFrac.toISOString()).toBe("2026-03-05T10:20:30.500000Z");
  });

  test("accepts Date, Timestamp, and bigint microseconds", () => {
    const date = new Date("2026-10-01T00:00:00.123Z");
    expect(toTimestamp(date).toISOString()).toBe("2026-10-01T00:00:00.123000Z");

    const existing = new Timestamp(1_700_000_000_654_321n);
    expect(toTimestamp(existing)).toBe(existing);
    expect(toTimestamp(1_700_000_000_654_321n).equals(existing)).toBe(true);
  });

  test("toOptionalTimestamp returns null for null/undefined and rejects invalid strings", () => {
    expect(toOptionalTimestamp(null)).toBeNull();
    expect(toOptionalTimestamp(undefined)).toBeNull();
    expect(() => toTimestamp("not-a-timestamp")).toThrow();
  });
});

describe("array and scalar conversion helpers", () => {
  test("toTextArray and toUuidArray handle JS arrays, null, and Postgres literals", () => {
    expect(toTextArray(null)).toEqual([]);
    expect(toTextArray(undefined)).toEqual([]);
    expect(toTextArray(["example.com", "sub.example.com"])).toEqual(["example.com", "sub.example.com"]);
    expect(toTextArray("{}")).toEqual([]);
    expect(toTextArray("{a,b}")).toEqual(["a", "b"]);
    expect(toTextArray('{"a","b c","x\\"y\\\\z"}')).toEqual(["a", "b c", 'x"y\\z']);

    const id1 = "11111111-1111-4111-8111-111111111111";
    const id2 = "22222222-2222-4222-8222-222222222222";
    expect(toUuidArray(`{${id1},${id2}}`).map(String)).toEqual([id1, id2]);
    expect(() => toTextArray("not-an-array")).toThrow();
  });

  test("toUuid, toOptionalUuid, toInt, toBool, toOptionalString, toJson", () => {
    const id = "123e4567-e89b-42d3-a456-426614174000";
    expect(toUuid(id).toString()).toBe(id);
    expect(toOptionalUuid(null)).toBeNull();
    expect(toOptionalUuid(id)?.toString()).toBe(id);

    expect(toInt(42)).toBe(42n);
    expect(toInt("9007199254740993")).toBe(9007199254740993n);
    expect(() => toInt(1.5)).toThrow();

    expect(toBool(true)).toBe(true);
    expect(toBool("t")).toBe(true);
    expect(toBool("f")).toBe(false);

    expect(toOptionalString(null)).toBeNull();
    expect(toOptionalString("abc")).toBe("abc");

    expect(toOptionalJson(null)).toBeNull();
    expect(toJson('{"a":1}')).toBeDefined();
  });
});

describe("verifyRowCounts", () => {
  test("passes when every table matches exactly", () => {
    const counts = Object.fromEntries(LIVE_TABLES.map((t, i) => [t, i]));
    const result = verifyRowCounts(counts, { ...counts });
    expect(result.ok).toBe(true);
    expect(result.mismatches).toEqual([]);
    expect(result.results).toHaveLength(LIVE_TABLES.length);
  });

  test("reports every mismatched or missing table", () => {
    const source = { users: 10, pages: 5, comments: 20 };
    const target = { users: 10, pages: 4 };
    const result = verifyRowCounts(source, target, ["users", "pages", "comments"]);
    expect(result.ok).toBe(false);
    expect(result.mismatches).toEqual([
      { table: "pages", source: 5, target: 4, match: false },
      { table: "comments", source: 20, target: -1, match: false },
    ]);
  });
});

describeDb("migrateFromPostgres against hoie-database", () => {
  test("copies all 25 tables including child-before-parent self-refs and is idempotent", async () => {
    const tables = await sharedDb.describe();
    if (!tables.some((t) => t.name === "users")) {
      // Schema is created by doc-server on start; skip when running against an uninitialized db.
      return;
    }

    const tx = await sharedDb.begin();
    try {
      // Clear any rows left by earlier tests (rolled back in finally).
      for (const table of [...LIVE_TABLES].reverse()) {
        await tx.delete(Delete.rows(Query.table(table)));
      }
      const ts = "2026-10-15T12:34:56.789123Z";
      const u1 = "10000000-0000-4000-8000-000000000001";
      const u2 = "10000000-0000-4000-8000-000000000002";
      const spaceId = "20000000-0000-4000-8000-000000000001";
      const pChild = "30000000-0000-4000-8000-000000000001";
      const pParent = "30000000-0000-4000-8000-000000000002";
      const cChild = "40000000-0000-4000-8000-000000000001";
      const cParent = "40000000-0000-4000-8000-000000000002";

      // Intentionally put children BEFORE parents in users, pages, and comments
      // to exercise the two-pass self-reference handling.
      const pgData: Record<string, Record<string, unknown>[]> = {
        users: [
          {
            id: u2,
            email: "child@example.com",
            name: "Child",
            password_hash: null,
            avatar: null,
            role: "member",
            locale: null,
            timezone: null,
            preferences: "{}",
            invited_by: u1,
            last_login_at: null,
            deactivated_at: null,
            created_at: ts,
            updated_at: ts,
            auth_sub: null,
            email_from_provider: false,
          },
          {
            id: u1,
            email: "owner@example.com",
            name: "Owner",
            password_hash: "hash",
            avatar: null,
            role: "owner",
            locale: "en",
            timezone: "UTC",
            preferences: '{"theme":"dark"}',
            invited_by: null,
            last_login_at: ts,
            deactivated_at: null,
            created_at: ts,
            updated_at: ts,
            auth_sub: "sub-1",
            email_from_provider: true,
          },
        ],
        spaces: [
          {
            id: spaceId,
            name: "General",
            slug: "general",
            description: null,
            icon: null,
            settings: "{}",
            created_by: u1,
            created_at: ts,
            updated_at: ts,
          },
        ],
        workspace: [
          {
            id: 1,
            name: "Acme",
            description: null,
            logo: null,
            email_domains: ["example.com"],
            settings: "{}",
            default_space_id: spaceId,
            created_at: ts,
            updated_at: ts,
          },
        ],
        pages: [
          {
            id: pChild,
            slug_id: "child123",
            space_id: spaceId,
            parent_id: pParent,
            position: "a0",
            title: "Child Page",
            icon: null,
            cover: null,
            content: '{"type":"doc","content":[]}',
            text_content: "hello",
            doc_version: 2,
            creator_id: u1,
            last_editor_id: u2,
            contributor_ids: [u1, u2],
            created_at: ts,
            updated_at: ts,
            deleted_at: null,
            deleted_by: null,
            is_base: false,
          },
          {
            id: pParent,
            slug_id: "parent12",
            space_id: spaceId,
            parent_id: null,
            position: "a0",
            title: "Parent Page",
            icon: null,
            cover: null,
            content: '{"type":"doc","content":[]}',
            text_content: "root",
            doc_version: 1,
            creator_id: u1,
            last_editor_id: u1,
            contributor_ids: [u1],
            created_at: ts,
            updated_at: ts,
            deleted_at: null,
            deleted_by: null,
            is_base: false,
          },
        ],
        comments: [
          {
            id: cChild,
            page_id: pChild,
            parent_id: cParent,
            author_id: u2,
            body: '{"type":"doc","content":[]}',
            quote: null,
            anchored: false,
            created_at: ts,
            updated_at: ts,
            edited_at: null,
            resolved_at: null,
            resolved_by: null,
          },
          {
            id: cParent,
            page_id: pChild,
            parent_id: null,
            author_id: u1,
            body: '{"type":"doc","content":[]}',
            quote: "hello",
            anchored: true,
            created_at: ts,
            updated_at: ts,
            edited_at: null,
            resolved_at: null,
            resolved_by: null,
          },
        ],
      };

      const fakePg: PgQuerySource = {
        async unsafe(sql: string) {
          const countMatch = /^SELECT count\(\*\)::bigint AS n FROM (\w+)$/.exec(sql);
          if (countMatch) {
            const table = countMatch[1]!;
            return [{ n: String((pgData[table] ?? []).length) }];
          }
          const pageMatch = / FROM (\w+)(?: WHERE \w+\.(\w+) > '([^']+)'::uuid)? ORDER BY \w+\.(\w+) ASC LIMIT (\d+)$/.exec(sql);
          if (pageMatch) {
            const [, table, whereCol, cursor, orderCol, limitStr] = pageMatch;
            let rows = [...(pgData[table!] ?? [])].sort((a, b) => String(a[orderCol!]).localeCompare(String(b[orderCol!])));
            if (whereCol && cursor) {
              rows = rows.filter((r) => String(r[whereCol]) > cursor);
            }
            return rows.slice(0, Number(limitStr));
          }
          const fromMatch = / FROM (\w+)$/.exec(sql);
          if (fromMatch) {
            return pgData[fromMatch[1]!] ?? [];
          }
          throw new Error(`unexpected SQL in test: ${sql}`);
        },
      };

      const silent = { out: () => {}, err: () => {} };
      const first = await migrateFromPostgres(fakePg, tx, silent);
      expect(first.ok).toBe(true);
      expect(first.mismatches).toEqual([]);

      const childPage = await tx.queryOne(Query.table("pages").key([pChild]).columns(["parent_id", "contributor_ids", "updated_at"]));
      expect(String(childPage.get("parent_id"))).toBe(pParent);
      expect((childPage.get("contributor_ids") as Uuid[]).map(String)).toEqual([u1, u2]);
      expect((childPage.get("updated_at") as Timestamp).toISOString()).toBe(ts);

      // Re-running is idempotent.
      const second = await migrateFromPostgres(fakePg, tx, silent);
      expect(second.ok).toBe(true);
      expect(second.mismatches).toEqual([]);
    } finally {
      await tx.rollback();
    }
  });
});

describe("keyset pagination and sub-batching", () => {
  test("advances cursors across multiple pages, handles exact pageSize boundary, sub-batches inserts, logs progress, and updates cross-page self-refs", async () => {
    const ts = "2026-10-15T12:34:56.000000Z";
    const spaceId = "20000000-0000-4000-8000-000000000001";
    const pageUuid = (n: number) => `30000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
    const verUuid = (n: number) => `50000000-0000-4000-8000-${String(n).padStart(12, "0")}`;

    // 250 pages (> pageSize 200) where page 1's parent is page 250 (on page 2) -> cross-page self-ref.
    const pages = Array.from({ length: 250 }, (_, i) => ({
      id: pageUuid(i + 1),
      slug_id: `slug-${i + 1}`,
      space_id: spaceId,
      parent_id: i === 0 ? pageUuid(250) : null,
      position: "a0",
      title: `Page ${i + 1}`,
      icon: null,
      cover: null,
      content: null,
      text_content: null,
      doc_version: 0,
      creator_id: null,
      last_editor_id: null,
      contributor_ids: [],
      created_at: ts,
      updated_at: ts,
      deleted_at: null,
      deleted_by: null,
      is_base: false,
    }));

    // 600 page_versions (exact multiple of pageSize 100 -> exercises rows.length === 0 termination and >=500 progress log).
    const pageVersions = Array.from({ length: 600 }, (_, i) => ({
      id: verUuid(i + 1),
      page_id: pageUuid(1),
      title: `V${i + 1}`,
      icon: null,
      content: null,
      editor_id: null,
      contributor_ids: [],
      created_at: ts,
    }));

    const pgData: Record<string, Record<string, unknown>[]> = {
      pages,
      page_versions: pageVersions,
    };

    const pageQueries: string[] = [];
    const fakePg: PgQuerySource = {
      async unsafe(sql: string) {
        const countMatch = /^SELECT count\(\*\)::bigint AS n FROM (\w+)$/.exec(sql);
        if (countMatch) return [{ n: String((pgData[countMatch[1]!] ?? []).length) }];
        const pageMatch = / FROM (\w+)(?: WHERE (\w+)\.(\w+) > '([^']+)'::uuid)? ORDER BY (\w+)\.(\w+) ASC LIMIT (\d+)$/.exec(sql);
        if (pageMatch) {
          const [, table, whereTbl, whereCol, cursor, orderTbl, orderCol, limitStr] = pageMatch;
          expect(orderTbl).toBe(table!);
          if (whereTbl) expect(whereTbl).toBe(table!);
          pageQueries.push(sql);
          let rows = [...(pgData[table!] ?? [])].sort((a, b) => String(a[orderCol!]).localeCompare(String(b[orderCol!])));
          if (whereCol && cursor) rows = rows.filter((r) => String(r[whereCol]) > cursor);
          return rows.slice(0, Number(limitStr));
        }
        const fromMatch = / FROM (\w+)$/.exec(sql);
        if (fromMatch) return pgData[fromMatch[1]!] ?? [];
        throw new Error(`unexpected SQL: ${sql}`);
      },
    };

    const insertBatches: Record<string, number[]> = {};
    const updates: { table: string }[] = [];
    const insertedCounts: Record<string, number> = {};
    const fakeTarget = {
      async insert(stmt: { spec: { table: string; source: { kind: string; rows?: unknown[][] } } }) {
        const table = stmt.spec.table;
        const n = stmt.spec.source.rows?.length ?? 0;
        (insertBatches[table] ??= []).push(n);
        insertedCounts[table] = (insertedCounts[table] ?? 0) + n;
        return { affected: n };
      },
      async update(stmt: { spec: { rows: { table: string } } }) {
        updates.push({ table: stmt.spec.rows.table });
        return { affected: 1 };
      },
      async queryOne(query: { spec: { table: string } }) {
        const n = insertedCounts[query.spec.table] ?? 0;
        return { int: () => n };
      },
    };

    const logs: string[] = [];
    const result = await migrateFromPostgres(fakePg, fakeTarget as never, {
      out: (l) => logs.push(l),
      err: (l) => logs.push(`ERR:${l}`),
    });

    expect(result.ok).toBe(true);
    // pages: 250 rows -> 2 keyset pages (200 + 50), 10 sub-batches of 25
    expect(pageQueries.filter((q) => q.includes("FROM pages "))).toHaveLength(2);
    expect(insertBatches.pages).toEqual(Array(10).fill(25));
    // Cross-page self-ref update ran once for page 1 -> page 250
    expect(updates).toEqual([{ table: "pages" }]);
    // page_versions: 600 rows (exact multiple of 100) -> 7 keyset queries (6 full + 1 empty terminator), 60 sub-batches of 10
    expect(pageQueries.filter((q) => q.includes("FROM page_versions "))).toHaveLength(7);
    expect(insertBatches.page_versions).toEqual(Array(60).fill(10));
    // Progress log emitted at >= 500 rows
    expect(logs).toContain("  page_versions: read=500 inserted=500...");
  });
});
