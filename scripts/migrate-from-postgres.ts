// One-shot data migration from PostgreSQL (SOURCE_POSTGRES_URL) to
// hoie-database (TARGET_DATABASE_URL).
//
// Assumes the target schema has already been created (start doc-server once
// against TARGET_DATABASE_URL, or let it run schema::migrate()). Copies all 25
// application tables in topological foreign-key order, handles self-referencing
// foreign keys (users.invited_by, pages.parent_id, comments.parent_id) in two
// passes so parent ordering never fails, uses ON CONFLICT DO NOTHING so re-runs
// are idempotent, and verifies exact per-table row counts after copying.
//
//   SOURCE_POSTGRES_URL=postgres://... \
//   TARGET_DATABASE_URL=database://... \
//   bun run db:migrate-from-postgres

import {
  Client,
  type Db,
  Insert,
  type JsonValue,
  Query,
  Timestamp,
  Update,
  Uuid,
  type Value,
  count,
  json,
} from "@hoie/database-client";
import { SQL } from "bun";

/** All 25 tables in topological foreign-key order (matches src/server/src/schema.rs). */
export const LIVE_TABLES = [
  "users",
  "sessions",
  "user_tokens",
  "groups",
  "group_members",
  "invitations",
  "spaces",
  "workspace",
  "space_members",
  "pages",
  "page_versions",
  "comments",
  "files",
  "shares",
  "favorites",
  "watchers",
  "labels",
  "page_labels",
  "page_links",
  "synced_blocks",
  "notifications",
  "base_properties",
  "base_rows",
  "base_views",
  "realtime_leader",
] as const;

export type LiveTable = (typeof LIVE_TABLES)[number];

export interface Output {
  out(line: string): void;
  err(line: string): void;
}

const BATCH_SIZE = 100;

const ISO_TIMESTAMP_RE =
  /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})(?:\.(\d+))?(Z|[+-]\d{2}(?::?\d{2})?)?$/i;

/**
 * Converts a PostgreSQL timestamp (ISO/RFC-3339 string with microsecond
 * precision, Date, bigint microseconds, or Timestamp) into a database
 * Timestamp without losing sub-millisecond precision when given a string or
 * bigint.
 */
export function toTimestamp(value: unknown): Timestamp {
  if (value instanceof Timestamp) return value;
  if (value instanceof Date) return Timestamp.fromDate(value);
  if (typeof value === "bigint") return new Timestamp(value);
  if (typeof value === "number") {
    if (!Number.isFinite(value)) throw new RangeError(`invalid timestamp number: ${value}`);
    return Timestamp.fromMillis(value);
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    const match = ISO_TIMESTAMP_RE.exec(trimmed);
    if (match) {
      const year = Number(match[1]);
      const month = Number(match[2]);
      const day = Number(match[3]);
      const hour = Number(match[4]);
      const minute = Number(match[5]);
      const second = Number(match[6]);
      const fracRaw = match[7] ?? "";
      const tz = match[8] ?? "Z";
      const baseMs = Date.UTC(year, month - 1, day, hour, minute, second);
      if (Number.isNaN(baseMs)) throw new RangeError(`invalid timestamp: ${JSON.stringify(value)}`);
      let offsetMinutes = 0;
      if (tz !== "Z" && tz !== "z") {
        const sign = tz[0] === "-" ? -1 : 1;
        const digits = tz.slice(1).replace(":", "");
        const tzHours = Number(digits.slice(0, 2));
        const tzMins = digits.length >= 4 ? Number(digits.slice(2, 4)) : 0;
        offsetMinutes = sign * (tzHours * 60 + tzMins);
      }
      const utcMs = BigInt(baseMs) - BigInt(offsetMinutes) * 60_000n;
      const fracMicros = BigInt(fracRaw.slice(0, 6).padEnd(6, "0"));
      return new Timestamp(utcMs * 1000n + fracMicros);
    }
    const parsed = new Date(trimmed);
    if (Number.isNaN(parsed.getTime())) throw new RangeError(`invalid timestamp: ${JSON.stringify(value)}`);
    return Timestamp.fromDate(parsed);
  }
  throw new TypeError(`unsupported timestamp value: ${typeof value}`);
}

export function toOptionalTimestamp(value: unknown): Timestamp | null {
  return value === null || value === undefined ? null : toTimestamp(value);
}

/**
 * Converts a PostgreSQL TEXT[] or UUID[] column (already-decoded string[] or
 * Postgres array literal string like `{"a","b c"}`) into a string[].
 */
export function toTextArray(value: unknown): string[] {
  if (value === null || value === undefined) return [];
  if (Array.isArray(value)) return value.map((item) => String(item));
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!trimmed.startsWith("{") || !trimmed.endsWith("}")) {
      throw new SyntaxError(`invalid Postgres array literal: ${JSON.stringify(value)}`);
    }
    const inner = trimmed.slice(1, -1);
    if (inner === "") return [];
    const items: string[] = [];
    let i = 0;
    while (i < inner.length) {
      if (inner[i] === '"') {
        i++;
        let item = "";
        let closed = false;
        while (i < inner.length) {
          const ch = inner[i]!;
          if (ch === "\\") {
            i++;
            if (i >= inner.length) throw new SyntaxError(`unterminated escape in array: ${JSON.stringify(value)}`);
            item += inner[i]!;
            i++;
          } else if (ch === '"') {
            i++;
            closed = true;
            break;
          } else {
            item += ch;
            i++;
          }
        }
        if (!closed) throw new SyntaxError(`unterminated quoted item in array: ${JSON.stringify(value)}`);
        items.push(item);
        if (i < inner.length) {
          if (inner[i] !== ",") throw new SyntaxError(`expected comma in array: ${JSON.stringify(value)}`);
          i++;
        }
      } else {
        const comma = inner.indexOf(",", i);
        const end = comma === -1 ? inner.length : comma;
        items.push(inner.slice(i, end));
        i = comma === -1 ? inner.length : comma + 1;
      }
    }
    return items;
  }
  throw new TypeError(`unsupported array value: ${typeof value}`);
}

export function toUuid(value: unknown): Uuid {
  if (value instanceof Uuid) return value;
  if (typeof value === "string") return Uuid.parse(value);
  if (value instanceof Uint8Array && value.length === 16) return new Uuid(value);
  throw new TypeError(`unsupported uuid value: ${typeof value}`);
}

export function toOptionalUuid(value: unknown): Uuid | null {
  return value === null || value === undefined ? null : toUuid(value);
}

export function toUuidArray(value: unknown): Uuid[] {
  return toTextArray(value).map((item) => toUuid(item));
}

export function toInt(value: unknown): bigint {
  if (typeof value === "bigint") return value;
  if (typeof value === "number") {
    if (!Number.isInteger(value)) throw new RangeError(`expected integer, got ${value}`);
    return BigInt(value);
  }
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (!/^-?\d+$/.test(trimmed)) throw new SyntaxError(`invalid integer string: ${JSON.stringify(value)}`);
    return BigInt(trimmed);
  }
  throw new TypeError(`unsupported integer value: ${typeof value}`);
}

export function toBool(value: unknown): boolean {
  if (typeof value === "boolean") return value;
  if (value === "t" || value === "true" || value === 1) return true;
  if (value === "f" || value === "false" || value === 0) return false;
  throw new TypeError(`unsupported boolean value: ${String(value)}`);
}

export function toOptionalString(value: unknown): string | null {
  return value === null || value === undefined ? null : String(value);
}

export function toJson(value: unknown): Value {
  if (typeof value === "string") {
    return json(JSON.parse(value) as JsonValue);
  }
  return json((value ?? null) as JsonValue);
}

export function toOptionalJson(value: unknown): Value {
  if (value === null || value === undefined) return null;
  return toJson(value);
}

export interface RowCountCheck {
  table: string;
  source: number;
  target: number;
  match: boolean;
}

export interface RowCountVerification {
  ok: boolean;
  results: RowCountCheck[];
  mismatches: RowCountCheck[];
}

/**
 * Compares per-table source and target row counts across every expected table.
 * Any missing count or inequality marks the verification as failed.
 */
export function verifyRowCounts(
  sourceCounts: Readonly<Record<string, number>>,
  targetCounts: Readonly<Record<string, number>>,
  tables: readonly string[] = LIVE_TABLES,
): RowCountVerification {
  const results: RowCountCheck[] = [];
  const mismatches: RowCountCheck[] = [];
  for (const table of tables) {
    const source = sourceCounts[table];
    const target = targetCounts[table];
    if (source === undefined || target === undefined) {
      const check: RowCountCheck = {
        table,
        source: source ?? -1,
        target: target ?? -1,
        match: false,
      };
      results.push(check);
      mismatches.push(check);
      continue;
    }
    const match = source === target;
    const check: RowCountCheck = { table, source, target, match };
    results.push(check);
    if (!match) mismatches.push(check);
  }
  return { ok: mismatches.length === 0, results, mismatches };
}

type PgRow = Record<string, unknown>;

interface TableSpec {
  name: LiveTable;
  columns: readonly string[];
  selectSql: string;
  mapRow: (row: PgRow) => Value[];
  /**
   * Optional self-referencing FK column (e.g. `parent_id`, `invited_by`).
   * Pass 1 inserts rows with this column set to `null`; pass 2 updates the
   * column for rows whose source value was non-null so any parent order or
   * cycle succeeds cleanly.
   */
  selfRef?: {
    idCol: string;
    refCol: string;
  };
  /**
   * Keyset-paginate reads from Postgres by UUID primary key so large tables
   * (e.g. `pages`, `page_versions`) never buffer all rows in memory at once.
   */
  paginate?: {
    idCol: string;
    pageSize: number;
    batchSize: number;
  };
}

function tsExpr(colName: string): string {
  return `to_char(${colName} AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS ${colName}`;
}

const TABLE_SPECS: readonly TableSpec[] = [
  {
    name: "users",
    columns: [
      "id",
      "email",
      "name",
      "password_hash",
      "avatar",
      "role",
      "locale",
      "timezone",
      "preferences",
      "invited_by",
      "last_login_at",
      "deactivated_at",
      "created_at",
      "updated_at",
      "auth_sub",
      "email_from_provider",
    ],
    selectSql: `SELECT id::text AS id, email, name, password_hash, avatar, role, locale, timezone, preferences::text AS preferences, invited_by::text AS invited_by, ${tsExpr("last_login_at")}, ${tsExpr("deactivated_at")}, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, auth_sub, email_from_provider FROM users`,
    selfRef: { idCol: "id", refCol: "invited_by" },
    mapRow: (r) => [
      toUuid(r.id),
      String(r.email),
      String(r.name),
      toOptionalString(r.password_hash),
      toOptionalString(r.avatar),
      String(r.role),
      toOptionalString(r.locale),
      toOptionalString(r.timezone),
      toJson(r.preferences ?? {}),
      toOptionalUuid(r.invited_by),
      toOptionalTimestamp(r.last_login_at),
      toOptionalTimestamp(r.deactivated_at),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      toOptionalString(r.auth_sub),
      toBool(r.email_from_provider),
    ],
  },
  {
    name: "sessions",
    columns: [
      "id",
      "user_id",
      "token_hash",
      "user_agent",
      "ip",
      "created_at",
      "last_seen_at",
      "expires_at",
      "auth_sid",
      "auth_refresh_token",
      "auth_recheck_at",
    ],
    selectSql: `SELECT id::text AS id, user_id::text AS user_id, token_hash, user_agent, ip, ${tsExpr("created_at")}, ${tsExpr("last_seen_at")}, ${tsExpr("expires_at")}, auth_sid, auth_refresh_token, ${tsExpr("auth_recheck_at")} FROM sessions`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.user_id),
      String(r.token_hash),
      toOptionalString(r.user_agent),
      toOptionalString(r.ip),
      toTimestamp(r.created_at),
      toTimestamp(r.last_seen_at),
      toTimestamp(r.expires_at),
      toOptionalString(r.auth_sid),
      toOptionalString(r.auth_refresh_token),
      toOptionalTimestamp(r.auth_recheck_at),
    ],
  },
  {
    name: "user_tokens",
    columns: ["id", "user_id", "purpose", "token_hash", "expires_at", "created_at"],
    selectSql: `SELECT id::text AS id, user_id::text AS user_id, purpose, token_hash, ${tsExpr("expires_at")}, ${tsExpr("created_at")} FROM user_tokens`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.user_id),
      String(r.purpose),
      String(r.token_hash),
      toTimestamp(r.expires_at),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "groups",
    columns: ["id", "name", "description", "is_default", "created_by", "created_at", "updated_at"],
    selectSql: `SELECT id::text AS id, name, description, is_default, created_by::text AS created_by, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM groups`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.name),
      toOptionalString(r.description),
      toBool(r.is_default),
      toOptionalUuid(r.created_by),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "group_members",
    columns: ["group_id", "user_id", "created_at"],
    selectSql: `SELECT group_id::text AS group_id, user_id::text AS user_id, ${tsExpr("created_at")} FROM group_members`,
    mapRow: (r) => [toUuid(r.group_id), toUuid(r.user_id), toTimestamp(r.created_at)],
  },
  {
    name: "invitations",
    columns: ["id", "email", "role", "group_ids", "token_hash", "invited_by", "created_at"],
    selectSql: `SELECT id::text AS id, email, role, group_ids, token_hash, invited_by::text AS invited_by, ${tsExpr("created_at")} FROM invitations`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.email),
      String(r.role),
      toUuidArray(r.group_ids),
      String(r.token_hash),
      toOptionalUuid(r.invited_by),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "spaces",
    columns: ["id", "name", "slug", "description", "icon", "settings", "created_by", "created_at", "updated_at"],
    selectSql: `SELECT id::text AS id, name, slug, description, icon, settings::text AS settings, created_by::text AS created_by, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM spaces`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.name),
      String(r.slug),
      toOptionalString(r.description),
      toOptionalString(r.icon),
      toJson(r.settings ?? {}),
      toOptionalUuid(r.created_by),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "workspace",
    columns: ["id", "name", "description", "logo", "email_domains", "settings", "default_space_id", "created_at", "updated_at"],
    selectSql: `SELECT id, name, description, logo, email_domains, settings::text AS settings, default_space_id::text AS default_space_id, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM workspace`,
    mapRow: (r) => [
      toInt(r.id),
      String(r.name),
      toOptionalString(r.description),
      toOptionalString(r.logo),
      toTextArray(r.email_domains),
      toJson(r.settings ?? {}),
      toOptionalUuid(r.default_space_id),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "space_members",
    columns: ["id", "space_id", "user_id", "group_id", "role", "added_by", "created_at"],
    selectSql: `SELECT id::text AS id, space_id::text AS space_id, user_id::text AS user_id, group_id::text AS group_id, role, added_by::text AS added_by, ${tsExpr("created_at")} FROM space_members`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.space_id),
      toOptionalUuid(r.user_id),
      toOptionalUuid(r.group_id),
      String(r.role),
      toOptionalUuid(r.added_by),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "pages",
    columns: [
      "id",
      "slug_id",
      "space_id",
      "parent_id",
      "position",
      "title",
      "icon",
      "cover",
      "content",
      "text_content",
      "doc_version",
      "creator_id",
      "last_editor_id",
      "contributor_ids",
      "created_at",
      "updated_at",
      "deleted_at",
      "deleted_by",
      "is_base",
    ],
    selectSql: `SELECT id::text AS id, slug_id, space_id::text AS space_id, parent_id::text AS parent_id, position, title, icon, cover, content::text AS content, text_content, doc_version, creator_id::text AS creator_id, last_editor_id::text AS last_editor_id, contributor_ids, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, ${tsExpr("deleted_at")}, deleted_by::text AS deleted_by, is_base FROM pages`,
    selfRef: { idCol: "id", refCol: "parent_id" },
    paginate: { idCol: "id", pageSize: 200, batchSize: 25 },
    mapRow: (r) => [
      toUuid(r.id),
      String(r.slug_id),
      toUuid(r.space_id),
      toOptionalUuid(r.parent_id),
      String(r.position),
      toOptionalString(r.title),
      toOptionalString(r.icon),
      toOptionalString(r.cover),
      toOptionalJson(r.content),
      toOptionalString(r.text_content),
      toInt(r.doc_version),
      toOptionalUuid(r.creator_id),
      toOptionalUuid(r.last_editor_id),
      toUuidArray(r.contributor_ids),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      toOptionalTimestamp(r.deleted_at),
      toOptionalUuid(r.deleted_by),
      toBool(r.is_base),
    ],
  },
  {
    name: "page_versions",
    columns: ["id", "page_id", "title", "icon", "content", "editor_id", "contributor_ids", "created_at"],
    selectSql: `SELECT id::text AS id, page_id::text AS page_id, title, icon, content::text AS content, editor_id::text AS editor_id, contributor_ids, ${tsExpr("created_at")} FROM page_versions`,
    paginate: { idCol: "id", pageSize: 100, batchSize: 10 },
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.page_id),
      toOptionalString(r.title),
      toOptionalString(r.icon),
      toOptionalJson(r.content),
      toOptionalUuid(r.editor_id),
      toUuidArray(r.contributor_ids),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "comments",
    columns: [
      "id",
      "page_id",
      "parent_id",
      "author_id",
      "body",
      "quote",
      "anchored",
      "created_at",
      "updated_at",
      "edited_at",
      "resolved_at",
      "resolved_by",
    ],
    selectSql: `SELECT id::text AS id, page_id::text AS page_id, parent_id::text AS parent_id, author_id::text AS author_id, body::text AS body, quote, anchored, ${tsExpr("created_at")}, ${tsExpr("updated_at")}, ${tsExpr("edited_at")}, ${tsExpr("resolved_at")}, resolved_by::text AS resolved_by FROM comments`,
    selfRef: { idCol: "id", refCol: "parent_id" },
    paginate: { idCol: "id", pageSize: 200, batchSize: 25 },
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.page_id),
      toOptionalUuid(r.parent_id),
      toOptionalUuid(r.author_id),
      toJson(r.body),
      toOptionalString(r.quote),
      toBool(r.anchored),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
      toOptionalTimestamp(r.edited_at),
      toOptionalTimestamp(r.resolved_at),
      toOptionalUuid(r.resolved_by),
    ],
  },
  {
    name: "files",
    columns: [
      "id",
      "purpose",
      "page_id",
      "space_id",
      "uploader_id",
      "name",
      "mime",
      "size",
      "storage_key",
      "created_at",
      "updated_at",
    ],
    selectSql: `SELECT id::text AS id, purpose, page_id::text AS page_id, space_id::text AS space_id, uploader_id::text AS uploader_id, name, mime, size, storage_key, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM files`,
    paginate: { idCol: "id", pageSize: 200, batchSize: 50 },
    mapRow: (r) => [
      toUuid(r.id),
      String(r.purpose),
      toOptionalUuid(r.page_id),
      toOptionalUuid(r.space_id),
      toOptionalUuid(r.uploader_id),
      String(r.name),
      String(r.mime),
      toInt(r.size),
      String(r.storage_key),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "shares",
    columns: ["id", "key", "page_id", "include_children", "search_indexing", "created_by", "created_at", "updated_at"],
    selectSql: `SELECT id::text AS id, key, page_id::text AS page_id, include_children, search_indexing, created_by::text AS created_by, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM shares`,
    mapRow: (r) => [
      toUuid(r.id),
      String(r.key),
      toUuid(r.page_id),
      toBool(r.include_children),
      toBool(r.search_indexing),
      toOptionalUuid(r.created_by),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "favorites",
    columns: ["id", "user_id", "page_id", "space_id", "created_at"],
    selectSql: `SELECT id::text AS id, user_id::text AS user_id, page_id::text AS page_id, space_id::text AS space_id, ${tsExpr("created_at")} FROM favorites`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.user_id),
      toOptionalUuid(r.page_id),
      toOptionalUuid(r.space_id),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "watchers",
    columns: ["id", "user_id", "page_id", "space_id", "created_at"],
    selectSql: `SELECT id::text AS id, user_id::text AS user_id, page_id::text AS page_id, space_id::text AS space_id, ${tsExpr("created_at")} FROM watchers`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.user_id),
      toOptionalUuid(r.page_id),
      toOptionalUuid(r.space_id),
      toTimestamp(r.created_at),
    ],
  },
  {
    name: "labels",
    columns: ["id", "name", "created_at"],
    selectSql: `SELECT id::text AS id, name, ${tsExpr("created_at")} FROM labels`,
    mapRow: (r) => [toUuid(r.id), String(r.name), toTimestamp(r.created_at)],
  },
  {
    name: "page_labels",
    columns: ["page_id", "label_id", "created_at"],
    selectSql: `SELECT page_id::text AS page_id, label_id::text AS label_id, ${tsExpr("created_at")} FROM page_labels`,
    mapRow: (r) => [toUuid(r.page_id), toUuid(r.label_id), toTimestamp(r.created_at)],
  },
  {
    name: "page_links",
    columns: ["source_id", "target_id"],
    selectSql: "SELECT source_id::text AS source_id, target_id::text AS target_id FROM page_links",
    mapRow: (r) => [toUuid(r.source_id), toUuid(r.target_id)],
  },
  {
    name: "synced_blocks",
    columns: ["page_id", "block_id", "content", "updated_at"],
    selectSql: `SELECT page_id::text AS page_id, block_id, content::text AS content, ${tsExpr("updated_at")} FROM synced_blocks`,
    mapRow: (r) => [toUuid(r.page_id), String(r.block_id), toJson(r.content), toTimestamp(r.updated_at)],
  },
  {
    name: "notifications",
    columns: ["id", "user_id", "kind", "actor_id", "page_id", "comment_id", "data", "created_at", "read_at", "emailed_at"],
    selectSql: `SELECT id::text AS id, user_id::text AS user_id, kind, actor_id::text AS actor_id, page_id::text AS page_id, comment_id::text AS comment_id, data::text AS data, ${tsExpr("created_at")}, ${tsExpr("read_at")}, ${tsExpr("emailed_at")} FROM notifications`,
    paginate: { idCol: "id", pageSize: 200, batchSize: 50 },
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.user_id),
      String(r.kind),
      toOptionalUuid(r.actor_id),
      toOptionalUuid(r.page_id),
      toOptionalUuid(r.comment_id),
      toJson(r.data ?? {}),
      toTimestamp(r.created_at),
      toOptionalTimestamp(r.read_at),
      toOptionalTimestamp(r.emailed_at),
    ],
  },
  {
    name: "base_properties",
    columns: ["page_id", "id", "name", "type", "options", "is_primary", "position", "created_at", "updated_at"],
    selectSql: `SELECT page_id::text AS page_id, id, name, type, options::text AS options, is_primary, position, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM base_properties`,
    mapRow: (r) => [
      toUuid(r.page_id),
      String(r.id),
      String(r.name),
      String(r.type),
      toJson(r.options ?? {}),
      toBool(r.is_primary),
      String(r.position),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "base_rows",
    columns: ["id", "page_id", "cells", "position", "creator_id", "last_editor_id", "created_at", "updated_at"],
    selectSql: `SELECT id::text AS id, page_id::text AS page_id, cells::text AS cells, position, creator_id::text AS creator_id, last_editor_id::text AS last_editor_id, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM base_rows`,
    paginate: { idCol: "id", pageSize: 200, batchSize: 25 },
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.page_id),
      toJson(r.cells ?? {}),
      String(r.position),
      toOptionalUuid(r.creator_id),
      toOptionalUuid(r.last_editor_id),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "base_views",
    columns: ["id", "page_id", "name", "type", "config", "position", "creator_id", "created_at", "updated_at"],
    selectSql: `SELECT id::text AS id, page_id::text AS page_id, name, type, config::text AS config, position, creator_id::text AS creator_id, ${tsExpr("created_at")}, ${tsExpr("updated_at")} FROM base_views`,
    mapRow: (r) => [
      toUuid(r.id),
      toUuid(r.page_id),
      String(r.name),
      String(r.type),
      toJson(r.config ?? {}),
      String(r.position),
      toOptionalUuid(r.creator_id),
      toTimestamp(r.created_at),
      toTimestamp(r.updated_at),
    ],
  },
  {
    name: "realtime_leader",
    columns: ["id", "holder", "expires_at"],
    selectSql: `SELECT id, holder, ${tsExpr("expires_at")} FROM realtime_leader`,
    mapRow: (r) => [toInt(r.id), String(r.holder), toTimestamp(r.expires_at)],
  },
];

export interface PgQuerySource {
  unsafe(query: string): Promise<unknown>;
}

async function insertSlice(
  target: Db,
  spec: TableSpec,
  rows: PgRow[],
  batchSize: number,
  selfIdIdx: number,
  selfRefIdx: number,
  deferredUpdates: { id: Value; ref: Value }[],
): Promise<number> {
  let inserted = 0;
  for (let start = 0; start < rows.length; start += batchSize) {
    const slice = rows.slice(start, start + batchSize);
    let stmt = Insert.into(spec.name).columns(spec.columns).onConflictDoNothing();
    for (const row of slice) {
      const mapped = spec.mapRow(row);
      if (selfRefIdx >= 0 && mapped[selfRefIdx] !== null) {
        deferredUpdates.push({ id: mapped[selfIdIdx]!, ref: mapped[selfRefIdx]! });
        mapped[selfRefIdx] = null;
      }
      stmt = stmt.values(mapped);
    }
    const res = await target.insert(stmt);
    inserted += res.affected;
  }
  return inserted;
}

async function copyTable(
  pg: PgQuerySource,
  target: Db,
  spec: TableSpec,
  io: Output,
): Promise<{ read: number; inserted: number }> {
  const selfRefIdx = spec.selfRef ? spec.columns.indexOf(spec.selfRef.refCol) : -1;
  const selfIdIdx = spec.selfRef ? spec.columns.indexOf(spec.selfRef.idCol) : -1;
  const deferredUpdates: { id: Value; ref: Value }[] = [];

  let read = 0;
  let inserted = 0;

  if (spec.paginate) {
    const { idCol, pageSize, batchSize } = spec.paginate;
    let cursor: string | null = null;
    let nextReport = 500;
    for (;;) {
      const qualifiedId = `${spec.name}.${idCol}`;
      const sql =
        cursor === null
          ? `${spec.selectSql} ORDER BY ${qualifiedId} ASC LIMIT ${pageSize}`
          : `${spec.selectSql} WHERE ${qualifiedId} > '${cursor}'::uuid ORDER BY ${qualifiedId} ASC LIMIT ${pageSize}`;
      const rows = (await pg.unsafe(sql)) as PgRow[];
      if (rows.length === 0) break;
      read += rows.length;
      inserted += await insertSlice(target, spec, rows, batchSize, selfIdIdx, selfRefIdx, deferredUpdates);
      cursor = toUuid(rows[rows.length - 1]![idCol]).toString();
      if (read >= nextReport) {
        io.out(`  ${spec.name}: read=${read} inserted=${inserted}...`);
        nextReport += 500;
      }
      if (rows.length < pageSize) break;
    }
  } else {
    const rows = (await pg.unsafe(spec.selectSql)) as PgRow[];
    read = rows.length;
    inserted = await insertSlice(target, spec, rows, BATCH_SIZE, selfIdIdx, selfRefIdx, deferredUpdates);
  }

  if (spec.selfRef && deferredUpdates.length > 0) {
    for (const { id, ref } of deferredUpdates) {
      await target.update(Update.table(spec.name).key([id]).set(spec.selfRef.refCol, ref));
    }
  }

  return { read, inserted };
}

export async function migrateFromPostgres(
  pg: PgQuerySource,
  target: Db,
  io: Output = { out: (l) => console.log(l), err: (l) => console.error(l) },
): Promise<RowCountVerification> {
  for (const spec of TABLE_SPECS) {
    const { read, inserted } = await copyTable(pg, target, spec, io);
    io.out(`copied ${spec.name}: read=${read} inserted=${inserted}`);
  }

  const sourceCounts: Record<string, number> = {};
  const targetCounts: Record<string, number> = {};
  for (const table of LIVE_TABLES) {
    const pgCountRows = (await pg.unsafe(`SELECT count(*)::bigint AS n FROM ${table}`)) as { n: string | number | bigint }[];
    const pgRow = pgCountRows[0];
    sourceCounts[table] = Number(pgRow ? toInt(pgRow.n) : 0n);

    const targetRow = await target.queryOne(Query.table(table).whole().select("n", count()));
    targetCounts[table] = targetRow.int("n");
  }

  const verification = verifyRowCounts(sourceCounts, targetCounts);
  for (const check of verification.results) {
    const status = check.match ? "OK" : "MISMATCH";
    const line = `verify ${check.table}: source=${check.source} target=${check.target} [${status}]`;
    if (check.match) io.out(line);
    else io.err(line);
  }
  return verification;
}

async function main(): Promise<void> {
  const sourceUrl = process.env.SOURCE_POSTGRES_URL;
  const targetUrl = process.env.TARGET_DATABASE_URL;
  if (!sourceUrl || !targetUrl) {
    console.error("SOURCE_POSTGRES_URL and TARGET_DATABASE_URL must both be set.");
    process.exit(2);
  }
  const pg = new SQL(sourceUrl);
  const target = await Client.connect(targetUrl);
  let verification: RowCountVerification;
  try {
    verification = await migrateFromPostgres(pg, target);
  } finally {
    await pg.end();
    target.close();
  }
  if (!verification.ok) {
    console.error(`Migration row-count verification failed for ${verification.mismatches.length} table(s).`);
    process.exit(1);
  }
  console.log(`Migration complete: all ${LIVE_TABLES.length} tables verified.`);
}

if (import.meta.main) {
  await main();
}
