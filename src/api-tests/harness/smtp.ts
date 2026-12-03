import net from "node:net";
import { expectViolation, reportViolation } from "./contract";

/** One message the server under test delivered. */
export interface ReceivedMail {
  /** Envelope sender and recipient (MAIL FROM / RCPT TO). */
  from: string;
  to: string;
  /** Decoded headers, lower-cased names. */
  headers: Record<string, string>;
  subject: string;
  /** Decoded text/plain and text/html parts. */
  text: string;
  html: string;
  /** The message as it came over the wire, after dot-unstuffing. */
  raw: string;
}

export interface SmtpSession {
  /** Every command line the client sent, in order (AUTH payloads included). */
  commands: string[];
}

export interface SmtpCredentials {
  username: string;
  password: string;
}

export interface FakeSmtpOptions {
  /** Capability lines after the greeting line of the EHLO answer. Default: none. */
  capabilities?: string[];
  /**
   * The only user name and password `AUTH` takes, and a server that takes no mail before it: as a
   * submission server does. Default: no account, so `AUTH` (where offered) takes any.
   */
  credentials?: SmtpCredentials;
}

export interface FakeSmtp {
  port: number;
  /** Delivered messages, in order. */
  outbox: ReceivedMail[];
  sessions: SmtpSession[];
  /** The next `n` deliveries are refused with 451 at the end of DATA. */
  failNext(n: number): void;
  /** Resolves once the outbox holds `count` messages. */
  waitFor(count: number, timeoutMs?: number): Promise<ReceivedMail[]>;
  /** Resolves once no message has arrived for `quietMs`. */
  settle(quietMs?: number): Promise<void>;
  clear(): void;
  /**
   * Declares that the current test makes the server send `times` commands that break `rule` of the
   * dialog's rules (see `smtpDialog`): a real server refuses them too, and they fail the test otherwise.
   */
  expectViolation(rule: SmtpRule, times?: number): void;
  stop(): Promise<void>;
}

const decodeWords = (value: string) =>
  value.replace(/=\?UTF-8\?B\?([^?]*)\?=/gi, (_m, b64: string) => Buffer.from(b64, "base64").toString("utf8"));

const parseHeaders = (block: string) => {
  const headers: Record<string, string> = {};
  for (const line of block.replace(/\r\n[ \t]+/g, " ").split("\r\n")) {
    const colon = line.indexOf(":");
    if (colon > 0) headers[line.slice(0, colon).trim().toLowerCase()] = decodeWords(line.slice(colon + 1).trim());
  }
  return headers;
};

const parseMessage = (raw: string) => {
  const split = raw.indexOf("\r\n\r\n");
  const headers = parseHeaders(split < 0 ? raw : raw.slice(0, split));
  const body = split < 0 ? "" : raw.slice(split + 4);
  const boundary = /boundary="([^"]+)"/.exec(headers["content-type"] ?? "")?.[1];
  const parts: Record<string, string> = {};
  if (boundary) {
    for (const part of body.split(`--${boundary}`)) {
      const at = part.indexOf("\r\n\r\n");
      if (at < 0) continue;
      const partHeaders = parseHeaders(part.slice(0, at).trim());
      const type = (partHeaders["content-type"] ?? "").split(";")[0]!.trim();
      const content = part.slice(at + 4);
      parts[type] =
        (partHeaders["content-transfer-encoding"] ?? "").toLowerCase() === "base64"
          ? Buffer.from(content.replace(/\s+/g, ""), "base64").toString("utf8")
          : content;
    }
  }
  return { headers, text: parts["text/plain"] ?? "", html: parts["text/html"] ?? "" };
};

/**
 * The rules of the SMTP dialog, each named by what a real server answers when a client breaks it
 * (RFC 5321 §4.1.1, §4.1.4, §4.2.4 and §4.5.3.1, RFC 4954 for `AUTH`, RFC 3207 for `STARTTLS`; the
 * wording of the answers follows Postfix):
 *
 * - `line-length`: a command line longer than 512 octets with its CRLF (12288 for `AUTH` and its
 *   responses, RFC 4954 §4): 500.
 * - `command`: a command the server does not know: 500.
 * - `EHLO`: `EHLO` or `HELO` without the client's name: 501.
 * - `sequence`: a command out of order (mail before `EHLO`, a second `MAIL` inside a transaction,
 *   `RCPT` before `MAIL`, `DATA` before `RCPT`, `AUTH` inside a transaction or a second time,
 *   `STARTTLS` inside a transaction): 503.
 * - `MAIL`, `RCPT`, `DATA`, `QUIT`, `STARTTLS`, `AUTH`: the command's argument is not what the
 *   command takes (no `FROM:`/`TO:` path, an empty recipient, an argument where none belongs): 501.
 * - `parameter`: a `MAIL` or `RCPT` parameter of an extension the server did not announce: 555.
 * - `AUTH not offered`: `AUTH` when the `EHLO` answer announced none: 503.
 * - `AUTH mechanism`: a mechanism the `AUTH` line of the `EHLO` answer does not list (or one this fake
 *   cannot do: it does PLAIN and LOGIN): 504.
 * - `AUTH encoding`: a response that is not base64, or a PLAIN response that is not
 *   `authzid NUL authcid NUL password`: 501.
 * - `credentials`: other credentials than the fake's `credentials`: 535.
 * - `authentication required`: `MAIL` before `AUTH` on a fake with `credentials`: 530.
 * - `STARTTLS not offered`: `STARTTLS` when the `EHLO` answer did not announce it: 502.
 *
 * A broken rule is answered as a real server answers it and reported as a contract violation
 * (contract.ts). What a real server may refuse for reasons of its own (a `STARTTLS` the plain fake
 * announces but cannot do: 454; an `AUTH` the client cancels with `*`: 501) is answered the same way and is
 * no violation.
 */
export type SmtpRule =
  | "line-length"
  | "command"
  | "EHLO"
  | "sequence"
  | "MAIL"
  | "RCPT"
  | "DATA"
  | "QUIT"
  | "STARTTLS"
  | "AUTH"
  | "parameter"
  | "AUTH not offered"
  | "AUTH mechanism"
  | "AUTH encoding"
  | "credentials"
  | "authentication required"
  | "STARTTLS not offered";

/** What a fake gives the dialog of one connection, and what it does with what it hears. */
export interface SmtpDialogHooks {
  /** The fake's name in its answers. */
  name: string;
  /** Capability lines after the greeting line of the EHLO answer. */
  capabilities: string[];
  credentials?: SmtpCredentials;
  reply(line: string): void;
  /** Every line the client sent, as it came (AUTH responses included). */
  log(line: string): void;
  /** A message, after dot-unstuffing; returns the answer to the end of DATA. */
  message(from: string, to: string, raw: string): string;
  /** Upgrades the connection, right after the 220 answer to STARTTLS; absent when the fake cannot. */
  startTls?: () => void;
  /** Ends the connection after the answer to QUIT. */
  end(): void;
}

/** Extensions whose announcement allows a MAIL or RCPT parameter (RFC 1870, 6152, 6531, 3461, 4954). */
const PARAMETERS: Record<string, Record<string, string>> = {
  MAIL: { SIZE: "SIZE", BODY: "8BITMIME", SMTPUTF8: "SMTPUTF8", RET: "DSN", ENVID: "DSN", AUTH: "AUTH" },
  RCPT: { NOTIFY: "DSN", ORCPT: "DSN" },
};

const BASE64 = /^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/;
const decodeBase64 = (value: string): string | null => (BASE64.test(value) ? Buffer.from(value, "base64").toString("utf8") : null);

/**
 * The server's side of one SMTP connection, after its greeting, held to the rules of `SmtpRule`.
 * Returns the function to feed what the client sends.
 */
export const smtpDialog = (hooks: SmtpDialogHooks): ((chunk: string) => void) => {
  let buffer = "";
  let inData = false;
  let over = false;
  let greeted = false;
  let extended = false;
  let authenticated = false;
  let from: string | null = null;
  let recipients: string[] = [];
  let auth: { mechanism: "PLAIN" | "LOGIN"; step: "response" | "username" | "password"; username?: string } | null = null;

  const reply = hooks.reply;
  const refuse = (rule: SmtpRule, line: string, answer: string) => {
    reportViolation("smtp", rule, `${hooks.name} got "${line}" and answers "${answer}"`);
    reply(answer);
  };
  /** The extensions the EHLO answer announced: the first word of each line, upper-cased. */
  const offered = () => (extended ? hooks.capabilities.map((line) => line.trim().split(/\s+/)[0]!.toUpperCase()) : []);
  const mechanisms = () =>
    extended ? hooks.capabilities.filter((line) => /^AUTH\s/i.test(line.trim())).flatMap((line) => line.trim().split(/\s+/).slice(1).map((m) => m.toUpperCase())) : [];
  const reset = () => {
    from = null;
    recipients = [];
  };

  const authenticate = (line: string, username: string, password: string, authzid = "") => {
    const account = hooks.credentials;
    if (account && (username !== account.username || password !== account.password || (authzid !== "" && authzid !== username))) {
      return refuse("credentials", line, "535 5.7.8 authentication credentials invalid");
    }
    authenticated = true;
    reply("235 2.7.0 authentication successful");
  };
  const plain = (line: string, response: string) => {
    const decoded = decodeBase64(response);
    const parts = decoded?.split("\0");
    if (!parts || parts.length !== 3) return refuse("AUTH encoding", line, "501 5.5.2 cannot decode the PLAIN response");
    authenticate(line, parts[1]!, parts[2]!, parts[0]!);
  };
  /** A line that answers the server's 334 challenge. */
  const respond = (line: string) => {
    const state = auth!;
    auth = null;
    if (line === "*") return reply("501 5.0.0 authentication aborted");
    if (state.mechanism === "PLAIN") return plain(line, line);
    const value = decodeBase64(line);
    if (value === null) return refuse("AUTH encoding", line, "501 5.5.2 cannot decode the response");
    if (state.step === "username") {
      auth = { mechanism: "LOGIN", step: "password", username: value };
      return reply("334 UGFzc3dvcmQ6");
    }
    authenticate(line, state.username!, value);
  };

  const startAuth = (line: string, argument: string) => {
    if (!greeted) return refuse("sequence", line, "503 5.5.1 send EHLO first");
    if (!offered().includes("AUTH")) return refuse("AUTH not offered", line, "503 5.5.1 authentication not enabled");
    if (authenticated) return refuse("sequence", line, "503 5.5.1 already authenticated");
    if (from !== null) return refuse("sequence", line, "503 5.5.1 AUTH not permitted during a mail transaction");
    const [mechanism = "", initial, ...extra] = argument.split(" ");
    const upper = mechanism.toUpperCase();
    if (!upper || extra.length) return refuse("AUTH", line, "501 5.5.4 Syntax: AUTH mechanism [initial-response]");
    if (!mechanisms().includes(upper) || (upper !== "PLAIN" && upper !== "LOGIN")) return refuse("AUTH mechanism", line, "504 5.5.4 unrecognized authentication type");
    // RFC 4954 §4: "=" is an empty initial response.
    const response = initial === "=" ? "" : initial;
    if (upper === "PLAIN") {
      if (response !== undefined) return plain(line, response);
      auth = { mechanism: "PLAIN", step: "response" };
      return reply("334 ");
    }
    if (response === undefined) {
      auth = { mechanism: "LOGIN", step: "username" };
      return reply("334 VXNlcm5hbWU6");
    }
    const username = decodeBase64(response);
    if (username === null) return refuse("AUTH encoding", line, "501 5.5.2 cannot decode the response");
    auth = { mechanism: "LOGIN", step: "password", username };
    reply("334 UGFzc3dvcmQ6");
  };

  /** The parameter after the path that the announced extensions do not allow, if any. */
  const unknownParameter = (verb: "MAIL" | "RCPT", parameters: string) =>
    parameters
      .split(" ")
      .filter(Boolean)
      .find((parameter) => {
        const extension = PARAMETERS[verb]![parameter.split("=")[0]!.toUpperCase()];
        return !extension || !offered().includes(extension);
      });

  const command = (line: string) => {
    if (Buffer.byteLength(line) + 2 > (auth || /^AUTH /i.test(line) ? 12288 : 512)) return refuse("line-length", line, "500 5.5.2 line too long");
    if (auth) return respond(line);
    const space = line.indexOf(" ");
    const verb = (space < 0 ? line : line.slice(0, space)).toUpperCase();
    const argument = space < 0 ? "" : line.slice(space + 1);
    switch (verb) {
      case "EHLO":
      case "HELO": {
        if (!argument.trim()) return refuse("EHLO", line, `501 5.5.4 Syntax: ${verb} hostname`);
        // A new greeting ends a transaction that was open (RFC 5321 §4.1.4).
        reset();
        greeted = true;
        extended = verb === "EHLO";
        const lines = extended ? [hooks.name, ...hooks.capabilities] : [hooks.name];
        lines.forEach((l, i) => reply(`250${i === lines.length - 1 ? " " : "-"}${l}`));
        return;
      }
      case "MAIL": {
        if (!greeted) return refuse("sequence", line, "503 5.5.1 send EHLO first");
        if (from !== null) return refuse("sequence", line, "503 5.5.1 nested MAIL command");
        const match = /^FROM: ?(<[^<>]*>|[^\s<>]+)((?: \S+)*)$/i.exec(argument);
        if (!match) return refuse("MAIL", line, "501 5.5.4 Syntax: MAIL FROM:<address>");
        const parameter = unknownParameter("MAIL", match[2]!);
        if (parameter) return refuse("parameter", line, `555 5.5.4 unsupported option: ${parameter}`);
        if (hooks.credentials && !authenticated) return refuse("authentication required", line, "530 5.7.0 authentication required");
        from = match[1]!.replace(/^<|>$/g, "");
        return reply("250 2.1.0 ok");
      }
      case "RCPT": {
        if (from === null) return refuse("sequence", line, "503 5.5.1 need MAIL command");
        const match = /^TO: ?(<[^<>]+>|[^\s<>]+)((?: \S+)*)$/i.exec(argument);
        if (!match) return refuse("RCPT", line, "501 5.5.4 Syntax: RCPT TO:<address>");
        const parameter = unknownParameter("RCPT", match[2]!);
        if (parameter) return refuse("parameter", line, `555 5.5.4 unsupported option: ${parameter}`);
        recipients.push(match[1]!.replace(/^<|>$/g, ""));
        return reply("250 2.1.5 ok");
      }
      case "DATA":
        if (argument) return refuse("DATA", line, "501 5.5.4 Syntax: DATA");
        if (from === null) return refuse("sequence", line, "503 5.5.1 need MAIL command");
        if (!recipients.length) return refuse("sequence", line, "503 5.5.1 need RCPT command");
        inData = true;
        return reply("354 end data with <CR><LF>.<CR><LF>");
      case "RSET":
        reset();
        return reply("250 2.0.0 ok");
      case "NOOP":
        return reply("250 2.0.0 ok");
      // Known to every server, and answered without saying anything.
      case "VRFY":
        return reply("252 2.0.0 cannot verify the user, but will accept the message");
      case "HELP":
        return reply("214 2.0.0 see RFC 5321");
      case "QUIT":
        if (argument) return refuse("QUIT", line, "501 5.5.4 Syntax: QUIT");
        reply("221 2.0.0 bye");
        over = true;
        return hooks.end();
      case "AUTH":
        return startAuth(line, argument);
      case "STARTTLS":
        if (!offered().includes("STARTTLS")) return refuse("STARTTLS not offered", line, "502 5.5.1 STARTTLS not offered");
        if (argument) return refuse("STARTTLS", line, "501 5.5.4 Syntax error (no parameters allowed)");
        if (from !== null) return refuse("sequence", line, "503 5.5.1 MAIL transaction in progress");
        if (!hooks.startTls) return reply("454 4.7.0 TLS not available due to temporary reason");
        reply("220 2.0.0 ready to start TLS");
        over = true;
        return hooks.startTls();
      default:
        return refuse("command", line, "500 5.5.1 command unrecognized");
    }
  };

  return (chunk: string) => {
    buffer += chunk;
    while (!over) {
      if (inData) {
        const end = buffer.indexOf("\r\n.\r\n");
        if (end < 0) return;
        const raw = buffer.slice(0, end + 2).replace(/(^|\r\n)\.\./g, "$1.");
        buffer = buffer.slice(end + 5);
        inData = false;
        const answer = hooks.message(from!, recipients.at(-1)!, raw);
        reset();
        reply(answer);
        continue;
      }
      const index = buffer.indexOf("\r\n");
      if (index < 0) return;
      const line = buffer.slice(0, index);
      buffer = buffer.slice(index + 2);
      hooks.log(line);
      command(line);
    }
  };
};

/**
 * A small SMTP server on localhost. The servers under test deliver their mail
 * to it, so tests read what was sent the same way for both of them. It holds
 * the server's commands to the rules of `smtpDialog`.
 */
export const startFakeSmtp = async (options: FakeSmtpOptions = {}): Promise<FakeSmtp> => {
  const outbox: ReceivedMail[] = [];
  const sessions: SmtpSession[] = [];
  let failures = 0;
  let lastArrival = Date.now();
  const arrivals: (() => void)[] = [];

  const server = net.createServer((socket) => {
    const session: SmtpSession = { commands: [] };
    sessions.push(session);
    socket.setEncoding("utf8");
    socket.on("error", () => undefined);
    const reply = (line: string) => socket.write(line + "\r\n");
    reply("220 fake.smtp.test ESMTP");
    const feed = smtpDialog({
      name: "fake.smtp.test",
      capabilities: options.capabilities ?? [],
      credentials: options.credentials,
      reply,
      log: (line) => session.commands.push(line),
      message(from, to, raw) {
        if (failures > 0) {
          failures--;
          return "451 4.3.0 try again later";
        }
        outbox.push({ from, to, raw, subject: "", ...parseMessage(raw) });
        const mail = outbox[outbox.length - 1]!;
        mail.subject = mail.headers.subject ?? "";
        lastArrival = Date.now();
        for (const wake of arrivals.splice(0)) wake();
        return "250 2.0.0 queued";
      },
      end: () => socket.end(),
    });
    socket.on("data", feed);
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as net.AddressInfo;

  return {
    port,
    outbox,
    sessions,
    failNext(n) {
      failures = n;
    },
    async waitFor(count, timeoutMs = 5000) {
      const deadline = Date.now() + timeoutMs;
      while (outbox.length < count) {
        const left = deadline - Date.now();
        if (left <= 0) throw new Error(`expected ${count} mails, got ${outbox.length} after ${timeoutMs} ms`);
        await new Promise<void>((resolve) => {
          const timer = setTimeout(resolve, left);
          arrivals.push(() => {
            clearTimeout(timer);
            resolve();
          });
        });
      }
      return outbox;
    },
    async settle(quietMs = 250) {
      for (;;) {
        const idle = Date.now() - lastArrival;
        if (idle >= quietMs) return;
        await Bun.sleep(quietMs - idle);
      }
    },
    clear() {
      outbox.length = 0;
      sessions.length = 0;
    },
    expectViolation: (rule, times) => expectViolation("smtp", rule, times),
    stop: () =>
      new Promise<void>((resolve) => {
        server.close(() => resolve());
        // Idle keep-alive connections would keep `close` waiting.
        (server as net.Server & { closeAllConnections?: () => void }).closeAllConnections?.();
      }),
  };
};
