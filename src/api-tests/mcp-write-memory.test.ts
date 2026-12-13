import { readFileSync, writeFileSync } from "node:fs";
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { startServer, type Client, type TestServer } from "./harness";
import { callTool, connected } from "./harness/mcp";
import { createPage, createSpace } from "./harness/spaces-pages";
import { joinPage, openSocket } from "./harness/spaces-pages-ws";
import { join } from "./harness/realtime";
import type { Message } from "./harness/ws";

/*
 * What the server holds while the MCP connector writes the most it accepts (markdown_parse.rs, MAX_OUTPUT; tools.rs,
 * MAX_MARKDOWN_CHARS): the conversion, the page routes' copies and the live editing session, measured on a server of
 * its own as the process's resident memory. The server runs in a container of 128 MiB, about 35 of which it holds
 * idle. Writes run on one thread (tools.rs, on_writer), so what one frees the next reuses.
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

/**
 * The most a write may be: as many nodes as the parser builds (short paragraphs, two nodes each, its text and
 * itself), as much text as a tool takes (50,000 characters) in paragraphs, and the same text in one paragraph.
 */
const MOST_NODES = "Paragraph text.\n\n".repeat(1_490);
const MOST_TEXT = `${"x".repeat(98)}\n\n`.repeat(500);
const ONE_PARAGRAPH = "x".repeat(50_000);
/** How far one write, or several sent at once, may raise the process's memory. */
const PEAK_MIB = 32;
/** What the process may hold, idle memory included, after many writes: what it frees it keeps for the next. */
const HELD_MIB = 96;
/**
 * The same with six of those pages open in an editor: an open page's session stays, with its document (up to about
 * 4 MiB for the largest a write makes, as the editor has always kept an open page) and its recent steps for editors
 * that fall behind (up to 1 MiB, kept as text), and editors that catch up, all at once, are sent those steps.
 */
const HELD_OPEN_MIB = 120;

describe("POST /mcp writing the most it accepts", () => {
  test("holds the server's memory under its ceiling, one write, many at once or many in a row", async () => {
    const client = t.client();
    const c = await connected(client, "Agent", "write");
    const pages = await Promise.all([1, 2, 3, 4, 5, 6].map((n) => createPage(owner, { spaceId: space.id, title: `Long ${n}` })));
    // Warm up: a page session and a small write.
    await callTool(client, c.access, "update_page", { pageId: pages[0].id, markdown: "Warm." });

    /** How far above what it held before the process's memory rose while `write` ran, in MiB. */
    const peakOf = async (write: () => Promise<unknown>) => {
      resetPeak();
      const before = kib("VmRSS");
      await write();
      return (kib("VmHWM") - before) / 1024;
    };
    const written = { content: [{ type: "text", text: expect.any(String) }], structuredContent: expect.any(Object), isError: false };
    const write = (tool: string, pageId: string, markdown: string) => async () =>
      expect(await callTool(client, c.access, tool, { pageId, markdown })).toEqual(written);

    const peaks = [
      await peakOf(write("update_page", pages[0].id, MOST_NODES)),
      await peakOf(write("update_page", pages[1].id, MOST_TEXT)),
      await peakOf(write("update_page", pages[2].id, ONE_PARAGRAPH)),
      // Added to a page that already holds the most text: the route reads the page and the addition.
      await peakOf(write("append_to_page", pages[1].id, MOST_TEXT)),
    ];

    // Six at once: each is written in turn or refused as busy, never half done.
    const busy = { content: [{ type: "text", text: "Other changes are being written. Try again in a moment." }], isError: true };
    let many: any[] = [];
    peaks.push(
      await peakOf(async () => {
        many = await Promise.all(pages.map((page) => callTool(client, c.access, "update_page", { pageId: page.id, markdown: MOST_TEXT })));
      }),
    );
    for (const result of many) expect(result).toEqual(result.isError ? busy : written);
    expect(many.filter((result) => !result.isError).length).toBeGreaterThanOrEqual(4);
    for (const peak of peaks) expect(peak).toBeLessThan(PEAK_MIB);

    // Many in a row, of each kind: what the process holds levels off.
    for (const [i, page] of [...pages, ...pages, ...pages, ...pages].entries()) {
      await write("update_page", page.id, [MOST_NODES, MOST_TEXT, ONE_PARAGRAPH][i % 3]!)();
      expect(kib("VmRSS") / 1024).toBeLessThan(HELD_MIB);
    }

    // With every page open in an editor, written thirty times over: each session keeps its recent steps, until 1 MiB
    // of them as text (common/editor/collab.rs), each write one step.
    const editor = await openSocket(owner);
    for (const page of pages) expect(await joinPage(editor, page.id)).toMatchObject({ t: "joined", pageId: page.id });
    const broadcasts: Message[] = [];
    for (let round = 0; round < 30; round++) {
      for (const [i, page] of pages.entries()) {
        await write("update_page", page.id, [MOST_NODES, MOST_TEXT, ONE_PARAGRAPH][(round + i) % 3]!)();
        const broadcast = await editor.nextOf("steps", { pageId: page.id });
        if (i === 0) broadcasts.push(broadcast);
        expect(kib("VmRSS") / 1024).toBeLessThan(HELD_OPEN_MIB);
      }
    }

    // Editors that fall behind catch up from that history, one alone and then one on each page at once: what they
    // are sent is what the open editor was, and sending it holds the server under the same ceiling.
    // Ten of the largest writes fit in a page's history.
    const missed = broadcasts.slice(-10);
    const from = missed[0]!.version - missed[0]!.steps.length;
    const behind = await Promise.all(pages.map(() => openSocket(owner)));
    resetPeak();
    expect(await join(behind[0]!, pages[0].id, from)).toMatchObject({ t: "joined", pageId: pages[0].id, version: from });
    expect(await behind[0]!.nextOf("steps", { pageId: pages[0].id })).toEqual({
      t: "steps",
      pageId: pages[0].id,
      version: missed.at(-1)!.version,
      steps: missed.flatMap((m) => m.steps),
      clientIds: missed.flatMap((m) => m.clientIds),
    });
    await Promise.all(
      pages.map(async (page, i) => {
        const socket = behind[i]!;
        socket.send({ t: "join", pageId: page.id, version: from });
        await socket.nextOf("steps", { pageId: page.id });
      }),
    );
    expect(kib("VmHWM") / 1024).toBeLessThan(HELD_OPEN_MIB);
    await Promise.all([editor, ...behind].map((socket) => socket.close()));
  }, 300_000);
});
