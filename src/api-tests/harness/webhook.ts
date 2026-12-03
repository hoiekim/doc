import { expectViolation, reportViolation } from "./contract";
import { until } from "./server";

export interface WebhookPost {
  contentType: string | null;
  /** The body as JSON, or as text when it is not JSON. */
  body: any;
}

/**
 * The rules of Discord's "Execute Webhook" (`POST /webhooks/{id}/{token}`,
 * https://discord.com/developers/docs/resources/webhook#execute-webhook), each
 * named by what Discord answers when a request breaks it:
 *
 * - `method`: any other method than POST executes nothing (GET, PATCH and DELETE
 *   read, change or delete the webhook itself; the server has no business with
 *   them): 405.
 * - `path`: another address than the webhook's: 404, code 10015 (Unknown Webhook).
 * - `content-type`: a body Discord does not read as JSON. It also reads forms;
 *   the server sends JSON, and this fake reads nothing else: 400, code 50006
 *   (an unread body is an empty message).
 * - `json`: a body that is not JSON: 400, code 50109.
 * - `empty`: none of `content`, `embeds`, `components`, `sticker_ids`, `poll` or
 *   files: 400, code 50006 (Cannot send an empty message).
 * - `form`: a field outside Discord's limits (content of at most 2000
 *   characters, at most 10 embeds, an embed's title of at most 256, description
 *   of at most 4096, at most 25 fields, 6000 characters in all the embeds'
 *   text, a color from 0 to 0xFFFFFF, an ISO 8601 timestamp, `allowed_mentions`
 *   parsing only `roles`, `users` and `everyone`): 400, code 50035 (Invalid Form
 *   Body), the fields named in `errors`.
 *
 * A broken rule is answered that way and reported as a contract violation
 * (contract.ts).
 */
export type WebhookRule = "method" | "path" | "content-type" | "json" | "empty" | "form";

export interface FakeWebhook {
  /** The URL to give the server as `DISCORD_ALARM_WEBHOOK`. */
  url: string;
  /** What was posted to it, in order (refused requests included). */
  posts: WebhookPost[];
  /** The status it answers a valid post with. Default 204, as Discord does. */
  status: number;
  /** Resolves with the posts once there are at least `count`. */
  waitFor(count: number, timeoutMs?: number): Promise<WebhookPost[]>;
  /** Declares that the current test makes the server send `times` requests that break `rule`; they fail the test otherwise. */
  expectViolation(rule: WebhookRule, times?: number): void;
  stop(): Promise<void>;
}

const PATH = "/api/webhooks/1/token";

const discord = (status: number, body: Record<string, unknown>) => Response.json(body, { status });

const length = (value: unknown) => (typeof value === "string" ? [...value].length : 0);

/** The fields of a message Discord refuses, as `errors` names them (`embeds.0.title`), with why. */
const formErrors = (body: Record<string, any>): Record<string, string> => {
  const errors: Record<string, string> = {};
  const text = (path: string, value: unknown, max: number, required = false) => {
    if (value === undefined && !required) return;
    if (typeof value !== "string") errors[path] = "Must be a string.";
    else if (length(value) > max) errors[path] = `Must be ${max} or fewer in length.`;
  };
  text("content", body.content, 2000);
  text("username", body.username, 80);
  if (body.embeds !== undefined) {
    if (!Array.isArray(body.embeds)) errors.embeds = "Must be an array.";
    else {
      if (body.embeds.length > 10) errors.embeds = "Must be 10 or fewer in length.";
      let total = 0;
      body.embeds.forEach((embed: any, i: number) => {
        const at = `embeds.${i}`;
        if (!embed || typeof embed !== "object" || Array.isArray(embed)) {
          errors[at] = "Must be an object.";
          return;
        }
        text(`${at}.title`, embed.title, 256);
        text(`${at}.description`, embed.description, 4096);
        text(`${at}.footer.text`, embed.footer?.text, 2048);
        text(`${at}.author.name`, embed.author?.name, 256);
        if (embed.color !== undefined && !(Number.isInteger(embed.color) && embed.color >= 0 && embed.color <= 0xffffff)) {
          errors[`${at}.color`] = "Must be an integer from 0 to 16777215.";
        }
        if (
          embed.timestamp !== undefined &&
          !(typeof embed.timestamp === "string" && /^\d{4}-\d\d-\d\dT\d\d:\d\d(:\d\d(\.\d+)?)?(Z|[+-]\d\d:\d\d)$/.test(embed.timestamp) && !Number.isNaN(Date.parse(embed.timestamp)))
        ) {
          errors[`${at}.timestamp`] = "Could not interpret the value as an ISO 8601 timestamp.";
        }
        if (embed.fields !== undefined) {
          if (!Array.isArray(embed.fields) || embed.fields.length > 25) errors[`${at}.fields`] = "Must be an array of 25 or fewer.";
          else
            embed.fields.forEach((field: any, j: number) => {
              text(`${at}.fields.${j}.name`, field?.name, 256, true);
              text(`${at}.fields.${j}.value`, field?.value, 1024, true);
              total += length(field?.name) + length(field?.value);
            });
        }
        total += length(embed.title) + length(embed.description) + length(embed.footer?.text) + length(embed.author?.name);
      });
      if (total > 6000) errors.embeds = "Embed size exceeds maximum size of 6000.";
    }
  }
  const mentions = body.allowed_mentions;
  if (mentions !== undefined) {
    if (!mentions || typeof mentions !== "object" || Array.isArray(mentions)) errors.allowed_mentions = "Must be an object.";
    else if (mentions.parse !== undefined && !(Array.isArray(mentions.parse) && mentions.parse.every((p: unknown) => p === "roles" || p === "users" || p === "everyone"))) {
      errors["allowed_mentions.parse"] = 'Must be a list of "roles", "users" and "everyone".';
    }
  }
  return errors;
};

/** A stand-in for a Discord webhook, as strict as Discord about what it is sent (`WebhookRule`). */
export const startFakeWebhook = (): FakeWebhook => {
  const posts: WebhookPost[] = [];
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(req) {
      const contentType = req.headers.get("content-type");
      const text = await req.text();
      let body: any = text;
      let json = true;
      try {
        body = JSON.parse(text);
      } catch {
        json = false;
      }
      posts.push({ contentType, body });
      const refuse = (rule: WebhookRule, why: string, response: Response) => {
        reportViolation("webhook", rule, `${req.method} ${new URL(req.url).pathname}: ${why}`);
        return response;
      };
      if (new URL(req.url).pathname !== PATH) return refuse("path", "not the webhook's address", discord(404, { message: "Unknown Webhook", code: 10015 }));
      if (req.method !== "POST") return refuse("method", `${req.method} executes nothing`, discord(405, { message: "405: Method Not Allowed", code: 0 }));
      if ((contentType ?? "").split(";")[0]!.trim().toLowerCase() !== "application/json") {
        return refuse("content-type", `Content-Type ${contentType ?? "(none)"}`, discord(400, { message: "Cannot send an empty message", code: 50006 }));
      }
      if (!json) return refuse("json", "the body is not JSON", discord(400, { message: "The request body contains invalid JSON.", code: 50109 }));
      if (!body || typeof body !== "object" || Array.isArray(body)) {
        return refuse("form", "the body is not a JSON object", discord(400, { message: "Invalid Form Body", code: 50035, errors: { _errors: "Must be an object." } }));
      }
      const errors = formErrors(body);
      if (Object.keys(errors).length) {
        return refuse("form", JSON.stringify(errors), discord(400, { message: "Invalid Form Body", code: 50035, errors }));
      }
      const empty = !body.content && !(Array.isArray(body.embeds) && body.embeds.length) && !body.components?.length && !body.sticker_ids?.length && !body.poll;
      if (empty) return refuse("empty", "no content and no embeds", discord(400, { message: "Cannot send an empty message", code: 50006 }));
      return new Response(null, { status: hook.status });
    },
  });
  const hook: FakeWebhook = {
    url: `http://127.0.0.1:${server.port}${PATH}`,
    posts,
    status: 204,
    waitFor: (count, timeoutMs = 5000) => until(() => (posts.length >= count ? posts : null), timeoutMs, `${count} webhook posts`),
    expectViolation: (rule, times) => expectViolation("webhook", rule, times),
    stop: () => server.stop(true),
  };
  return hook;
};
