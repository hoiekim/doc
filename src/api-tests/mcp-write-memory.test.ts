import { readFileSync, writeFileSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { startServer, type Client, type TestServer } from "./harness";
import { callTool, connected } from "./harness/mcp";
import { createPage, createSpace } from "./harness/spaces-pages";

/*
 * What the server holds while the MCP connector writes the most it accepts (markdown_parse.rs, MAX_OUTPUT):
 * the conversion, the page routes' copies and the live editing session, measured on a server of its own as the
 * process's peak resident memory. The server runs in a container of 128 MiB, about 35 of which it holds idle.
 */

let t: TestServer;
let owner: Client;
let space: any;
beforeAll(async () => {
  t = await startServer();
  ({ owner } = await t.setupOwner());
  space = await createSpace(owner, "Notebook", "notebook");
});

afterAll(async () => {
  await t.close();
});

const status = () => readFileSync(`/proc/${t.pid}/status`, "utf8");
const kib = (field: string) => Number(new RegExp(`^${field}:\\s+(\\d+) kB$`, "m").exec(status())![1]);

/** Starts the peak over from what the process holds now (`clear_refs`, Linux 4.0). */
const resetPeak = () => writeFileSync(`/proc/${t.pid}/clear_refs`, "5");

/** The most a write may make: two nodes for each paragraph, its text and itself. */
const LARGEST = "Paragraph text.\n\n".repeat(1_490);
const CEILING_MIB = 64;

describe("POST /mcp writing the most it accepts", () => {
  test("holds the server's memory under its ceiling, one write or many at once", async () => {
    const client = t.client();
    const c = await connected(client, "Agent", "write");
    const pages = await Promise.all([1, 2, 3, 4, 5, 6].map((n) => createPage(owner, { spaceId: space.id, title: `Long ${n}` })));
    // Warm up: a page session and a write of each kind, small.
    await callTool(client, c.access, "update_page", { pageId: pages[0].id, markdown: "Warm." });

    resetPeak();
    const before = kib("VmRSS");
    const one = await callTool(client, c.access, "update_page", { pageId: pages[0].id, markdown: LARGEST });
    expect(one.isError).toBe(false);
    const oneMib = (kib("VmHWM") - before) / 1024;

    resetPeak();
    const before2 = kib("VmRSS");
    const many = await Promise.all(pages.map((page) => callTool(client, c.access, "update_page", { pageId: page.id, markdown: LARGEST })));
    const manyMib = (kib("VmHWM") - before2) / 1024;
    // Each is written in turn or refused as busy, never half done.
    const busy = { content: [{ type: "text", text: "Other changes are being written. Try again in a moment." }], isError: true };
    for (const result of many) if (result.isError) expect(result).toEqual(busy);
    expect(many.filter((result) => !result.isError).length).toBeGreaterThanOrEqual(4);
    expect(oneMib).toBeLessThan(CEILING_MIB);
    expect(manyMib).toBeLessThan(CEILING_MIB);
  }, 120_000);
});
