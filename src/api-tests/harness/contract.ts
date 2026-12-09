import { check, type Answer } from "./header-policy";

/**
 * Contract violations: answers of the server that break its header policy (header-policy.ts), and
 * requests it sends to a fake of an outside service that the real service would refuse (oidc.ts, s3.ts,
 * smtp.ts, tls-smtp.ts, webhook.ts, monitor.ts). Each is collected here as it happens, and `preload.ts`
 * (loaded for every test file by `bunfig.toml`) fails the test that leaves any behind, in a global
 * `afterEach`: a violation fails its test even when the server coped with the fake's error answer, or the
 * test swallowed the error the client threw.
 *
 * A test that is about such a request says so beforehand with `expectViolation` (each fake has one): the
 * expected violations are not reported, and one that does not happen fails the test instead.
 */

export interface Violation {
  /** What noticed it: `header-policy`, or the fake (`oidc`, `s3`, `smtp`, `webhook`, `monitor`). */
  source: string;
  /** The fake's name for the rule that was broken (`code_verifier`, `content-length`…); empty for the header policy. */
  rule: string;
  detail: string;
}

interface Expectation {
  source: string;
  rule: string;
  left: number;
  /** Where the test asked for it. */
  where: string;
}

interface State {
  violations: Violation[];
  expectations: Expectation[];
  preloaded: boolean;
  /** `APP_URL` of each server the harness started, by port: it decides whether cookies are `Secure`. */
  appUrls: Map<number, string>;
}

// One state for the whole run, however the module is reached.
const KEY = Symbol.for("doc.api-tests.contract");
const state: State = ((globalThis as Record<symbol, State>)[KEY] ??= { violations: [], expectations: [], preloaded: false, appUrls: new Map() });

export const report = (violation: Violation) => {
  const expected = state.expectations.find((e) => e.source === violation.source && e.rule === violation.rule && e.left > 0);
  if (expected) expected.left--;
  else state.violations.push(violation);
};

/** A fake's report of a request the real service would refuse. */
export const reportViolation = (source: string, rule: string, detail: string) => report({ source, rule, detail });

/**
 * Declares that the current test makes the server send `times` requests that break `rule` of `source`'s
 * contract: they are not reported. Fewer than that fail the test as well.
 */
export const expectViolation = (source: string, rule: string, times = 1) => {
  const where = new Error().stack?.split("\n").find((line) => line.includes(".test.ts"))?.trim() ?? "";
  state.expectations.push({ source, rule, left: times, where });
};

/** The violations collected and the expectations not met since the last call, as lines; forgets them. */
export const settle = (): string[] => [
  ...state.violations.splice(0).map((v) => `[${v.source}${v.rule ? ` ${v.rule}` : ""}] ${v.detail}`),
  ...state.expectations
    .splice(0)
    .filter((e) => e.left > 0)
    .map((e) => `[${e.source} ${e.rule}] expected ${e.left} more violation(s) of this rule that did not happen (${e.where})`),
];

/** Called by preload.ts. */
export const markPreloaded = () => {
  state.preloaded = true;
};

/** Whether preload.ts runs, so that violations fail tests: bun reads `bunfig.toml` from the directory it is started in. */
export const isPreloaded = () => state.preloaded;

export const registerServer = (port: number, appUrl: string) => state.appUrls.set(port, appUrl);
export const unregisterServer = (port: number) => state.appUrls.delete(port);
export const appUrlOf = (url: string | URL): string | undefined => {
  try {
    return state.appUrls.get(Number(new URL(url).port));
  } catch {
    return undefined;
  }
};

export class HeaderPolicyError extends Error {
  constructor(readonly problems: string[]) {
    super(`the answer breaks the server's header policy (src/api-tests/harness/header-policy.ts):\n${problems.join("\n")}`);
  }
}

/**
 * Per request: the reason a test leaves this answer outside the header policy, because the test is about
 * an answer the policy does not describe. Keep these rare, and say why.
 */
export interface GuardOptions {
  outsideHeaderPolicy?: string;
}

/** Holds an answer to the header policy: a problem is collected (it fails the test) and thrown. */
export const guardAnswer = (answer: Answer, options: GuardOptions = {}) => {
  if (options.outsideHeaderPolicy) return;
  const problems = check(answer);
  if (!problems.length) return;
  for (const detail of problems) report({ source: "header-policy", rule: "", detail });
  throw new HeaderPolicyError(problems);
};

/** The same for a `Response` of the server under test that a test got some other way than through `Client`. */
export const guardResponse = (res: Response, request: { method?: string; url: string }, options: GuardOptions = {}) => {
  const url = new URL(request.url);
  guardAnswer({ method: request.method ?? "GET", path: url.pathname, status: res.status, headers: res.headers, appUrl: appUrlOf(url) }, options);
  return res;
};

/** `fetch` for a test that talks to the server under test without a `Client`; the answer is held to the policy. */
export const checkedFetch = async (url: string, init: RequestInit = {}, options: GuardOptions = {}): Promise<Response> =>
  guardResponse(await fetch(url, init), { method: init.method, url }, options);
