import { afterAll, afterEach } from "bun:test";
import { markPreloaded, settle } from "./contract";

/*
 * Loaded before every test file (`bunfig.toml`): a test that leaves a contract violation behind
 * (contract.ts) fails here, even when it caught the error its request threw. Violations noticed after the
 * last test, while files close their servers, fail the run in `afterAll`.
 */

markPreloaded();

const fail = () => {
  const left = settle();
  if (left.length) throw new Error(`contract violations (src/api-tests/harness/contract.ts):\n${left.join("\n")}`);
};

afterEach(fail);
afterAll(fail);
