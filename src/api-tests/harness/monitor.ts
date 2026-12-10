import { expectViolation, reportViolation } from "./contract";
import { until } from "./server";

export interface MonitorPush {
  /** When it arrived, in milliseconds since the epoch. */
  at: number;
  authorization: string | null;
  contentType: string | null;
  /** The body as JSON, or as text when it is not JSON. */
  body: any;
}

/**
 * The rules of the monitor's event API (`POST /events`, as the monitor documents it): a source pushes
 * one event or a list of 1 to 50 with its own token, and a push is taken whole or refused whole. Each rule
 * is named by what the monitor answers when a request breaks it:
 *
 * - `route`: anything but a POST to the events address. Sources only push; reading events takes an
 *   API key: 404 here.
 * - `authorization`: no `Authorization: Bearer <token>` header: 401. A token the monitor does not know
 *   is an ordinary 401, not a violation: which tokens it knows is its configuration.
 * - `size`: a body over 64 KiB: 413.
 * - `json`: a body that is not JSON: 400.
 * - `event`: a list that is empty or holds more than 50 events, or an event the monitor refuses: `kind`
 *   missing or not 1-64 of `[a-z0-9_.-]` starting with a letter or digit; `severity` not `info`,
 *   `warning` or `error`; `title` missing or blank; `detail` or `key` not a string; `threshold` not a
 *   threshold the monitor reads (`readsThreshold`); `id` not 1-128 bytes; `fields` not an object of at
 *   most 20 entries, each named with 1-64 characters (UTF-16 units) and holding a string, number, boolean
 *   or null: 400, the field named. An event with `notify`, which the monitor no longer reads, refuses the
 *   push with its own 400 (`NOTIFY_GONE`).
 *
 * Text over its length (`title` 200, `detail` 4000, a field's string 500) is cut by the monitor, not
 * refused. A broken rule is answered that way and reported as a contract violation (contract.ts).
 *
 * A push over the source's limits (its rate, or what it may store a day) is an ordinary answer, set with
 * `status`: the monitor answers 503 with `Retry-After` when the push holds an event it alarms on every time
 * (`threshold` exactly `">0"`, or an `error` one without a threshold), telling the source to post its
 * alarms itself, and 429 with `Retry-After` when none is.
 */
export type MonitorRule = "route" | "authorization" | "size" | "json" | "event";

export interface FakeMonitor {
  /** The URL to give the server as `MONITOR_EVENTS_URL`. */
  url: string;
  /** The token it takes, to give the server as `MONITOR_EVENTS_TOKEN`. */
  token: string;
  /** What was pushed to it, in order (refused pushes included). */
  pushes: MonitorPush[];
  /** The events of the pushes it took (202), in order. */
  events: any[];
  /**
   * The status it answers a valid push with. Default 202, `{ accepted, duplicates }`, as the monitor
   * does; any other is answered with `{ error }` and takes nothing, a 429 or 503 as over the source's limits.
   */
  status: number;
  /** `Retry-After` of a 429 or 503, in seconds. */
  retryAfter: string;
  /** Resolves with the pushes once there are at least `count`. */
  waitFor(count: number, timeoutMs?: number): Promise<MonitorPush[]>;
  /** Resolves with the events taken once there are at least `count`. */
  waitForEvents(count: number, timeoutMs?: number): Promise<any[]>;
  /** Declares that the current test makes the server send `times` requests that break `rule`; they fail the test otherwise. */
  expectViolation(rule: MonitorRule, times?: number): void;
  stop(): Promise<void>;
}

const PATH = "/events";
const BODY_MAX = 64 * 1024;
const KIND = /^[a-z0-9][a-z0-9_.-]{0,63}$/;
/** What JavaScript's `trim` strips. */
const BLANK = /^[\s﻿]*$/;

const answer = (status: number, body: Record<string, unknown>, headers: Record<string, string> = {}) => Response.json(body, { status, headers });

/** The monitor's answer to a push with an event that has `notify`, whatever its value. */
const NOTIFY_GONE = 'notify is no longer read: send threshold ">0" to alarm on every event';

const THRESHOLD = /^>(\d{1,7})(?:\/(\d{1,7})([smhd]))?$/;
const SECONDS = { s: 1, m: 60, h: 3600, d: 86_400 } as const;

/**
 * Whether the monitor reads this `threshold`: `">0"`, alarming on every event, or `">N/<window>"`, alarming
 * once more than N events of the source and `key` came within the window, N 0 to 100,000 and the window a
 * whole number of `s`, `m`, `h` or `d` from 1s to 7d. `">N"` with N over 0 needs a window.
 */
const readsThreshold = (threshold: string): boolean => {
  const match = THRESHOLD.exec(threshold);
  if (!match) return false;
  const [, count, length, unit] = match;
  if (Number(count) > 100_000) return false;
  if (length === undefined) return Number(count) === 0;
  const seconds = Number(length) * SECONDS[unit as keyof typeof SECONDS];
  return seconds >= 1 && seconds <= 7 * SECONDS.d;
};

/** Why the monitor refuses this event, or null when it takes it. */
const eventProblem = (event: any): string | null => {
  if (!event || typeof event !== "object" || Array.isArray(event)) return "an event is a JSON object";
  const optionalString = (name: string) => event[name] === undefined || event[name] === null || typeof event[name] === "string";
  for (const name of ["kind", "severity", "title", "detail", "key", "threshold", "id"]) if (!optionalString(name)) return `${name} must be a string`;
  if (event.kind == null) return "kind is required";
  if (!KIND.test(event.kind)) return "kind must be 1-64 of a-z, 0-9, _ . - starting with a letter or digit";
  if (event.severity == null) return "severity is required";
  if (!["info", "warning", "error"].includes(event.severity)) return "severity must be info, warning or error";
  if (event.title == null || BLANK.test(event.title)) return "title is required";
  if (event.threshold != null && !readsThreshold(event.threshold)) {
    return 'threshold must be ">0", or ">N/<window>" with N at most 100000 and a window of 1s to 7d';
  }
  if (event.id != null) {
    const bytes = Buffer.byteLength(event.id);
    if (bytes < 1 || bytes > 128) return "id must be 1-128 bytes";
  }
  if (event.fields != null) {
    if (typeof event.fields !== "object" || Array.isArray(event.fields)) return "fields must be an object";
    const entries = Object.entries(event.fields);
    if (entries.length > 20) return "fields may hold at most 20 values";
    for (const [name, value] of entries) {
      if (name.length < 1 || name.length > 64) return "a field's name must be 1-64 characters";
      if (value !== null && !["string", "number", "boolean"].includes(typeof value)) return `fields.${name} must be a string, number, boolean or null`;
    }
  }
  return null;
};

/** A stand-in for the monitor's event API, as strict as the monitor about what it is pushed (`MonitorRule`). */
export const startFakeMonitor = (token = "monitor-token"): FakeMonitor => {
  const pushes: MonitorPush[] = [];
  const events: any[] = [];
  const seen = new Set<string>();
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(req) {
      const authorization = req.headers.get("authorization");
      const contentType = req.headers.get("content-type");
      const bytes = new Uint8Array(await req.arrayBuffer());
      const text = new TextDecoder().decode(bytes);
      let body: any = text;
      let json = true;
      try {
        body = JSON.parse(text);
      } catch {
        json = false;
      }
      pushes.push({ at: Date.now(), authorization, contentType, body });
      const refuse = (rule: MonitorRule, why: string, response: Response) => {
        reportViolation("monitor", rule, `${req.method} ${new URL(req.url).pathname}: ${why}`);
        return response;
      };
      if (req.method !== "POST" || new URL(req.url).pathname !== PATH) return refuse("route", "not a push to the events address", answer(404, { error: "Not found" }));
      const bearer = /^Bearer (.+)$/i.exec(authorization ?? "");
      if (!bearer) return refuse("authorization", `Authorization ${authorization === null ? "missing" : "not a bearer token"}`, answer(401, { error: "Unauthorized" }));
      if (bearer[1] !== token) return answer(401, { error: "Unauthorized" });
      if (bytes.length > BODY_MAX) return refuse("size", `${bytes.length} bytes`, answer(413, { error: "the body is over 64 KiB" }));
      if (!json) return refuse("json", "the body is not JSON", answer(400, { error: "the body is not JSON" }));
      const list = Array.isArray(body) ? body : [body];
      if (!list.length) return refuse("event", "an empty list", answer(400, { error: "the list holds no event" }));
      if (list.length > 50) return refuse("event", `${list.length} events`, answer(400, { error: "a push holds at most 50 events" }));
      const withNotify = list.findIndex((event) => event && typeof event === "object" && Object.hasOwn(event, "notify"));
      if (withNotify !== -1) return refuse("event", `event ${withNotify}: notify`, answer(400, { error: NOTIFY_GONE }));
      for (const [i, event] of list.entries()) {
        const problem = eventProblem(event);
        if (problem) {
          const error = list.length > 1 ? `event ${i}: ${problem}` : problem;
          return refuse("event", error, answer(400, { error }));
        }
      }
      if (monitor.status === 429) return answer(429, { error: "over the rate limit of 120 events a minute" }, { "Retry-After": monitor.retryAfter });
      if (monitor.status === 503) {
        return answer(503, { error: "over the rate limit of 120 events a minute: post its alarms yourself" }, { "Retry-After": monitor.retryAfter });
      }
      if (monitor.status === 404) return answer(404, { error: "Not found" });
      if (monitor.status !== 202) return answer(monitor.status, { error: "the monitor failed" });
      let accepted = 0;
      for (const event of list) {
        if (event.id != null && seen.has(event.id)) continue;
        if (event.id != null) seen.add(event.id);
        events.push(event);
        accepted++;
      }
      return answer(202, { accepted, duplicates: list.length - accepted });
    },
  });
  const monitor: FakeMonitor = {
    url: `http://127.0.0.1:${server.port}${PATH}`,
    token,
    pushes,
    events,
    status: 202,
    retryAfter: "1",
    waitFor: (count, timeoutMs = 5000) => until(() => (pushes.length >= count ? pushes : null), timeoutMs, `${count} pushes to the monitor`),
    waitForEvents: (count, timeoutMs = 5000) => until(() => (events.length >= count ? events : null), timeoutMs, `${count} events taken by the monitor`),
    expectViolation: (rule, times) => expectViolation("monitor", rule, times),
    stop: () => server.stop(true),
  };
  return monitor;
};
