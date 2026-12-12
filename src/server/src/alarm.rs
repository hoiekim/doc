//! Alarms: every error log line is pushed to the monitor's event API (`MONITOR_EVENTS_URL`), or posted to
//! the Discord webhook in `DISCORD_ALARM_WEBHOOK` when the monitor is not set or a push fails (`Outbox`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use crate::common::ids::uuid;
use crate::config::{config, MonitorEvents};
use crate::http::https_client;
use crate::jsutil::{js_json, take_chars, utf16_len};
use crate::logger::{iso, warn};
use crate::sso::{is_http, url_problem};

const WINDOW_MS: i64 = 60_000;

/// Alarms a minute across all messages. An outage logs many different errors at
/// once, and Discord accepts about thirty posts a minute to one webhook.
pub const MAX_ALARMS_PER_WINDOW: usize = 10;

const TITLE_MAX: usize = 256;
const DESCRIPTION_MAX: usize = 4000;
const COLOR: u32 = 0xed4245;

struct Limits {
    last_by_message: HashMap<String, i64>,
    recent: Vec<i64>,
}

static LIMITS: Mutex<Option<Limits>> = Mutex::new(None);

/// Whether an alarm for `message` may be sent at `now` (milliseconds), counting
/// it if so: one a minute for each message, and `MAX_ALARMS_PER_WINDOW` a minute in all.
pub fn admit_alarm(message: &str, now: i64) -> bool {
    let mut guard = LIMITS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let limits = guard.get_or_insert_with(|| Limits { last_by_message: HashMap::new(), recent: Vec::new() });
    limits.recent.retain(|at| now - at < WINDOW_MS);
    limits.last_by_message.retain(|_, at| now - *at < WINDOW_MS);
    if limits.last_by_message.contains_key(message) || limits.recent.len() >= MAX_ALARMS_PER_WINDOW {
        return false;
    }
    limits.last_by_message.insert(message.to_string(), now);
    limits.recent.push(now);
    true
}

pub fn reset_alarms() {
    *LIMITS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        format!("{}…", take_chars(text, max - 1))
    } else {
        text.to_string()
    }
}

/// Keeps text from closing the code block it is posted in: no two backticks stay adjacent.
fn defuse_fences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '`' && chars.peek() == Some(&'`') {
            out.push('\u{200b}');
        }
    }
    out
}

/// A field as the webhook and an event's detail list it: a string as it is, anything else as JSON.
fn field_line(name: &str, value: &Value) -> String {
    match value {
        Value::String(text) => format!("{name}: {text}"),
        other => format!("{name}: {}", js_json(other)),
    }
}

/// The webhook message for an error log line: its message as the title, its other fields one per line.
pub fn alarm_body(message: &str, fields: &Map<String, Value>, at: DateTime<Utc>) -> Value {
    let lines: Vec<String> = fields.iter().map(|(key, value)| field_line(key, value)).collect();
    json!({
        "allowed_mentions": { "parse": [] },
        "embeds": [{
            "title": cut(&format!("doc: {message}"), TITLE_MAX),
            "description": format!("```\n{}\n```", cut(&defuse_fences(&lines.join("\n")), DESCRIPTION_MAX)),
            "color": COLOR,
            "timestamp": iso(at),
        }],
    })
}

/// Sends an error log line on without waiting: to the monitor when `MONITOR_EVENTS_URL` and
/// `MONITOR_EVENTS_TOKEN` are set (`Outbox`), otherwise to `DISCORD_ALARM_WEBHOOK` when it is set.
/// A failure is logged as a warning: an error line would be sent on again.
pub fn send_alarm(message: &str, fields: Map<String, Value>) {
    let Ok(runtime) = Handle::try_current() else { return };
    let at = Utc::now();
    if let Some(outbox) = outbox() {
        outbox.send(&runtime, message, &fields, at);
    } else if let Some(webhook) = &config().alarm_webhook {
        post_alarm(&runtime, webhook, message, at, || js_json(&alarm_body(message, &fields, at)));
    }
}

/// Posts an alarm to the webhook when the limits admit it, without waiting; a failure is logged as a warning.
fn post_alarm(runtime: &Handle, webhook: &str, message: &str, at: DateTime<Utc>, body: impl FnOnce() -> String) {
    if !admit_alarm(message, at.timestamp_millis()) {
        return;
    }
    let body = body();
    let webhook = webhook.to_string();
    let message = message.to_string();
    runtime.spawn(async move {
        if let Err(error) = post(&webhook, body).await {
            warn("sending an alarm failed", json!({ "alarm": message, "error": error }));
        }
    });
}

async fn post(webhook: &str, body: String) -> Result<(), String> {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|error| error.to_string())?;
    let response = client
        .post(webhook)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("the webhook answered {}", status.as_u16()));
    }
    Ok(())
}

/// The kind of the event an error log line becomes.
const EVENT_KIND: &str = "log.error";
/// The `threshold` with which the monitor alarms on every event, within its cooldown for the event's key:
/// every error line's event has it.
const EVERY_EVENT: &str = ">0";
/// What the monitor takes in one push: a list of at most 50 events in at most 64 KiB.
const PUSH_EVENTS_MAX: usize = 50;
const PUSH_BYTES_MAX: usize = 64 * 1024;
/// What an event's fields hold: at most 20, a name of at most 64 UTF-16 units, a string of at most 500
/// (the monitor cuts a longer one; here it goes in the detail whole instead).
const FIELDS_MAX: usize = 20;
const FIELD_NAME_MAX: usize = 64;
const FIELD_VALUE_MAX: usize = 500;
const DETAIL_MAX: usize = 4000;
/// Alarms waiting for the monitor, in bytes. Past it, an alarm goes to the webhook instead: what waits
/// that long is stuck behind a monitor that does not answer.
const QUEUE_BYTES_MAX: usize = 1024 * 1024;
const PUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// After a push that could not be delivered or got a 5xx, before the one retry.
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long nothing is pushed after a 429 whose `Retry-After` gives no number of seconds,
/// and the longest wait a `Retry-After` is believed for.
const HOLD_DEFAULT: Duration = Duration::from_secs(60);
const HOLD_MAX: Duration = Duration::from_secs(600);
/// The warnings about the monitor are logged at most this often.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// Everything wrong with the monitor settings; the server refuses to start unless this is empty.
pub fn monitor_problems() -> Vec<String> {
    let url = config().monitor_events.as_ref().map(|monitor| monitor.url.as_str());
    url_problem("MONITOR_EVENTS_URL", url, is_http, "an http or https URL, without a query or fragment")
}

/// The event an error log line becomes, alarmed on every time (`EVERY_EVENT`). Its message is the title,
/// and the key the monitor's alarm cooldown groups by: messages are fixed text, and what varies is in the
/// fields. The fields are the event's fields; one an event's field can't hold (nested, a string over 500
/// UTF-16 units, past the twentieth) goes in the detail as a `name: value` line instead, nested values as
/// JSON.
pub fn alarm_event(id: &str, message: &str, fields: &Map<String, Value>) -> Value {
    let mut kept = Map::new();
    let mut rest = Vec::new();
    for (name, value) in fields {
        let fits = kept.len() < FIELDS_MAX
            && !name.is_empty()
            && utf16_len(name) <= FIELD_NAME_MAX
            && match value {
                Value::String(text) => utf16_len(text) <= FIELD_VALUE_MAX,
                Value::Array(_) | Value::Object(_) => false,
                _ => true,
            };
        if fits {
            kept.insert(name.clone(), value.clone());
        } else {
            rest.push(field_line(name, value));
        }
    }
    let mut event = json!({ "id": id, "kind": EVENT_KIND, "severity": "error", "threshold": EVERY_EVENT, "title": message, "key": message, "fields": kept });
    if !rest.is_empty() {
        event["detail"] = Value::String(cut(&rest.join("\n"), DETAIL_MAX));
    }
    event
}

fn outbox() -> Option<&'static Arc<Outbox>> {
    static OUTBOX: OnceLock<Option<Arc<Outbox>>> = OnceLock::new();
    OUTBOX
        .get_or_init(|| {
            let settings = config();
            settings.monitor_events.clone().map(|monitor| Arc::new(Outbox::new(monitor, settings.alarm_webhook.clone(), QUEUE_BYTES_MAX)))
        })
        .as_ref()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Alarms on their way to the monitor. Every error log line is queued, without the webhook's limits: the
/// monitor counts what it gets and keeps Discord quiet itself. One task at a time pushes what waits, in
/// lists. What the monitor can't take goes to the webhook, through `admit_alarm`, which keeps a flood of
/// refusals (the monitor's 503 when the app is over its limits) to ten posts a minute. The monitor answers
/// a 429 only to a push with no event whose threshold is `EVERY_EVENT`, and its `Retry-After` can be hours
/// away: until it has passed, or for ten minutes when it is further off (`hold_for`), nothing is pushed, an
/// alarm whose event has that threshold goes to the webhook, and any other is dropped.
struct Outbox {
    monitor: MonitorEvents,
    webhook: Option<String>,
    queue_bytes_max: usize,
    queue: Mutex<Queue>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Pending>,
    /// The size of what waits (`Pending::size`).
    bytes: usize,
    /// Whether a task is pushing what waits.
    pushing: bool,
    /// After a 429: nothing is pushed until then.
    held_until: Option<Instant>,
    /// Alarms dropped since the last warning that said how many.
    dropped: u64,
    dropped_warned: Option<Instant>,
    failure_warned: Option<Instant>,
}

impl Queue {
    /// Counts dropped alarms. The number to log, when no warning has said it in the last minute.
    fn drop_alarms(&mut self, count: usize, now: Instant) -> Option<u64> {
        self.dropped += count as u64;
        if self.dropped_warned.is_some_and(|at| now.duration_since(at) < WARN_EVERY) {
            return None;
        }
        self.dropped_warned = Some(now);
        Some(std::mem::take(&mut self.dropped))
    }
}

#[derive(Debug, PartialEq)]
struct Pending {
    message: String,
    /// The event's `threshold`. With `EVERY_EVENT`, the monitor alarms on each such event itself.
    threshold: &'static str,
    /// The event, as JSON.
    event: String,
    /// The webhook message, as JSON, when there is a webhook.
    webhook_body: Option<String>,
}

impl Pending {
    /// Whether the monitor alarms on every such event (`EVERY_EVENT`): when it can't take one, the webhook has to.
    fn alarms_on_every_event(&self) -> bool {
        self.threshold == EVERY_EVENT
    }

    fn size(&self) -> usize {
        self.message.len() + self.event.len() + self.webhook_body.as_ref().map_or(0, String::len)
    }
}

#[derive(Debug, PartialEq)]
enum Admitted {
    /// Queued; `start` when no task is pushing, so one has to.
    Queued { start: bool },
    /// The queue is full, or a hold is on and the alarm's threshold is `EVERY_EVENT`: the alarm, back, for the webhook.
    FallBack(Pending),
    /// Dropped during a hold; the number to log, if it is time to.
    Dropped(Option<u64>),
}

/// How a push went.
enum Pushed {
    Taken,
    /// A 429, how long to hold off, and why.
    TooMany(Duration, String),
    /// Not delivered, or a 5xx: worth one retry.
    Unreachable(String),
    /// Any other answer.
    Refused(String),
}

impl Outbox {
    fn new(monitor: MonitorEvents, webhook: Option<String>, queue_bytes_max: usize) -> Outbox {
        Outbox { monitor, webhook, queue_bytes_max, queue: Mutex::new(Queue::default()) }
    }

    fn send(self: &Arc<Self>, runtime: &Handle, message: &str, fields: &Map<String, Value>, at: DateTime<Utc>) {
        let pending = Pending {
            message: message.to_string(),
            // As `alarm_event` sends it.
            threshold: EVERY_EVENT,
            event: js_json(&alarm_event(&uuid(), message, fields)),
            webhook_body: self.webhook.as_ref().map(|_| js_json(&alarm_body(message, fields, at))),
        };
        match self.admit(pending, Instant::now()) {
            Admitted::Queued { start: true } => {
                let outbox = Arc::clone(self);
                runtime.spawn(async move { outbox.push_waiting().await });
            }
            Admitted::FallBack(pending) => self.fall_back(runtime, pending),
            Admitted::Dropped(Some(count)) => warn_dropped(count),
            Admitted::Queued { start: false } | Admitted::Dropped(None) => {}
        }
    }

    /// Queues an alarm, unless a hold is on or the queue is full.
    fn admit(&self, pending: Pending, now: Instant) -> Admitted {
        let mut queue = lock(&self.queue);
        if queue.held_until.is_some_and(|until| now < until) {
            if pending.alarms_on_every_event() {
                return Admitted::FallBack(pending);
            }
            return Admitted::Dropped(queue.drop_alarms(1, now));
        }
        queue.held_until = None;
        let size = pending.size();
        if queue.bytes + size > self.queue_bytes_max {
            return Admitted::FallBack(pending);
        }
        queue.bytes += size;
        queue.waiting.push_back(pending);
        let start = !queue.pushing;
        queue.pushing = true;
        Admitted::Queued { start }
    }

    /// The next list to push: the oldest alarms, as many as one push takes. Empty when nothing waits,
    /// and then no task is pushing any more.
    fn take_batch(&self) -> Vec<Pending> {
        let mut queue = lock(&self.queue);
        let mut batch = Vec::new();
        // The brackets, and a comma after each event but the last.
        let mut bytes = 1;
        while batch.len() < PUSH_EVENTS_MAX {
            let Some(size) = queue.waiting.front().map(|next| next.event.len() + 1) else { break };
            if !batch.is_empty() && bytes + size > PUSH_BYTES_MAX {
                break;
            }
            let Some(next) = queue.waiting.pop_front() else { break };
            queue.bytes = queue.bytes.saturating_sub(next.size());
            bytes += size;
            batch.push(next);
        }
        if batch.is_empty() {
            queue.pushing = false;
        }
        batch
    }

    /// Starts a hold after a 429. Of the refused alarms and those waiting, the ones whose threshold is
    /// `EVERY_EVENT` come back, for the webhook, and the others are dropped: with the number to log, if it is
    /// time to.
    fn hold(&self, wait: Duration, refused: Vec<Pending>, now: Instant) -> (Vec<Pending>, Option<u64>) {
        let mut queue = lock(&self.queue);
        queue.held_until = Some(now + wait);
        queue.bytes = 0;
        let waiting = std::mem::take(&mut queue.waiting);
        let (back, dropped): (Vec<Pending>, Vec<Pending>) = refused.into_iter().chain(waiting).partition(Pending::alarms_on_every_event);
        let count = if dropped.is_empty() { None } else { queue.drop_alarms(dropped.len(), now) };
        (back, count)
    }

    /// Whether to log a failed push: not when one was logged in the last minute.
    fn failure_to_warn(&self, now: Instant) -> bool {
        let mut queue = lock(&self.queue);
        if queue.failure_warned.is_some_and(|at| now.duration_since(at) < WARN_EVERY) {
            return false;
        }
        queue.failure_warned = Some(now);
        true
    }

    async fn push_waiting(self: Arc<Self>) {
        let client = https_client().redirect(reqwest::redirect::Policy::none()).timeout(PUSH_TIMEOUT).build();
        loop {
            let batch = self.take_batch();
            if batch.is_empty() {
                return;
            }
            let pushed = match &client {
                Ok(client) => self.push(client, &batch).await,
                Err(error) => Pushed::Refused(format!("the HTTP client could not be set up: {error}")),
            };
            let (error, back) = match pushed {
                Pushed::Taken => continue,
                Pushed::TooMany(wait, error) => {
                    let (back, dropped) = self.hold(wait, batch, Instant::now());
                    if let Some(count) = dropped {
                        warn_dropped(count);
                    }
                    (error, back)
                }
                Pushed::Unreachable(error) | Pushed::Refused(error) => (error, batch),
            };
            if self.failure_to_warn(Instant::now()) {
                warn("pushing alarms to the monitor failed", json!({ "error": error }));
            }
            let runtime = Handle::current();
            for pending in back {
                self.fall_back(&runtime, pending);
            }
        }
    }

    /// Pushes a list, and once more after a second, with the same ids, when it was not delivered or got a 5xx.
    async fn push(&self, client: &reqwest::Client, batch: &[Pending]) -> Pushed {
        let events: Vec<&str> = batch.iter().map(|pending| pending.event.as_str()).collect();
        let body = format!("[{}]", events.join(","));
        let first = self.attempt(client, &body).await;
        if !matches!(first, Pushed::Unreachable(_)) {
            return first;
        }
        tokio::time::sleep(RETRY_DELAY).await;
        self.attempt(client, &body).await
    }

    async fn attempt(&self, client: &reqwest::Client, body: &str) -> Pushed {
        let sent = client
            .post(&self.monitor.url)
            .header("Authorization", format!("Bearer {}", self.monitor.token))
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await;
        let response = match sent {
            Ok(response) => response,
            Err(error) => return Pushed::Unreachable(error_text(&error)),
        };
        let status = response.status();
        if status.is_success() {
            return Pushed::Taken;
        }
        let wait = hold_for(response.headers().get("retry-after").and_then(|value| value.to_str().ok()));
        // The monitor's refusal says why (`{"error": …}`).
        let said = match response.content_length() {
            Some(length) if length <= 4096 => response.bytes().await.ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()),
            _ => None,
        };
        let error = match said.as_ref().and_then(|body| body.get("error")).and_then(Value::as_str) {
            Some(error) => format!("the monitor answered {}: {}", status.as_u16(), cut(error, 200)),
            None => format!("the monitor answered {}", status.as_u16()),
        };
        match status.as_u16() {
            429 => Pushed::TooMany(wait, error),
            // A 503's `Retry-After` is not waited for: the retry comes a second later all the same.
            500..=599 => Pushed::Unreachable(error),
            _ => Pushed::Refused(error),
        }
    }

    fn fall_back(&self, runtime: &Handle, pending: Pending) {
        if let (Some(webhook), Some(body)) = (&self.webhook, pending.webhook_body) {
            post_alarm(runtime, webhook, &pending.message, Utc::now(), || body);
        }
    }
}

/// How long to hold off after a 429 with this `Retry-After`: its seconds, at least one and at most `HOLD_MAX`.
fn hold_for(retry_after: Option<&str>) -> Duration {
    match retry_after.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(seconds) => Duration::from_secs(seconds.max(1)).min(HOLD_MAX),
        None => HOLD_DEFAULT,
    }
}

fn warn_dropped(count: u64) {
    warn("alarms dropped over the monitor's limits", json!({ "alarms": count }));
}

/// A request's error with its causes: reqwest's own text leaves out why it failed (`connection refused`).
fn error_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_one_alarm_a_minute_per_message_and_ten_in_all() {
        // A year ahead of the real time, so an alarm another test thread counts meanwhile has aged out.
        let base = Utc::now().timestamp_millis() + 365 * 24 * 3_600_000;
        reset_alarms();
        assert!(admit_alarm("a", base));
        assert!(!admit_alarm("a", base + 59_999));
        assert!(admit_alarm("a", base + 60_000));
        for i in 0..9 {
            assert!(admit_alarm(&format!("m{i}"), base + 60_001));
        }
        assert!(!admit_alarm("another", base + 60_002));
        assert!(admit_alarm("another", base + 120_001));
        reset_alarms();
    }

    #[test]
    fn lists_the_fields_and_cuts_long_text() {
        let mut fields = Map::new();
        fields.insert("pageId".into(), json!("p1"));
        fields.insert("attempt".into(), json!(2));
        fields.insert("error".into(), json!("boom"));
        let at = DateTime::parse_from_rfc3339("2026-11-23T20:00:00Z").unwrap().with_timezone(&Utc);
        let body = alarm_body("saving page content failed", &fields, at);
        assert_eq!(
            body,
            json!({
                "allowed_mentions": { "parse": [] },
                "embeds": [{
                    "title": "doc: saving page content failed",
                    "description": "```\npageId: p1\nattempt: 2\nerror: boom\n```",
                    "color": 0xed4245,
                    "timestamp": "2026-11-23T20:00:00.000Z",
                }],
            })
        );
        let mut reported = Map::new();
        reported.insert("stack".into(), json!("a\n```\n[link](https://example.com)\n````"));
        let description = alarm_body("client error", &reported, at)["embeds"][0]["description"].as_str().unwrap().to_string();
        assert_eq!(description, "```\nstack: a\n`\u{200b}`\u{200b}`\n[link](https://example.com)\n`\u{200b}`\u{200b}`\u{200b}`\n```");
        let long = "é".repeat(300);
        let title = alarm_body(&long, &Map::new(), at)["embeds"][0]["title"].as_str().unwrap().to_string();
        assert_eq!(title.chars().count(), 256);
        assert!(title.ends_with("é…"));
    }

    #[test]
    fn makes_an_event_of_the_line_and_details_what_no_field_holds() {
        let mut fields = Map::new();
        fields.insert("pageId".into(), json!("p1"));
        fields.insert("attempt".into(), json!(2));
        fields.insert("retried".into(), json!(true));
        fields.insert("userId".into(), Value::Null);
        fields.insert("problems".into(), json!(["a", "b"]));
        // 500 UTF-16 units in 250 characters, then 502 in 251.
        fields.insert("short".into(), json!("😀".repeat(250)));
        fields.insert("long".into(), json!("😀".repeat(251)));
        fields.insert("n".repeat(65), json!("x"));
        fields.insert("error".into(), json!("boom"));
        assert_eq!(
            alarm_event("id-1", "saving page content failed", &fields),
            json!({
                "id": "id-1",
                "kind": "log.error",
                "severity": "error",
                "threshold": ">0",
                "title": "saving page content failed",
                "key": "saving page content failed",
                "fields": { "pageId": "p1", "attempt": 2, "retried": true, "userId": null, "short": "😀".repeat(250), "error": "boom" },
                "detail": format!("problems: [\"a\",\"b\"]\nlong: {}\n{}: x", "😀".repeat(251), "n".repeat(65)),
            })
        );

        let many: Map<String, Value> = (0..23).map(|i| (format!("f{i}"), json!(i))).collect();
        let event = alarm_event("id-2", "m", &many);
        assert_eq!(event["fields"].as_object().unwrap().keys().cloned().collect::<Vec<_>>(), (0..20).map(|i| format!("f{i}")).collect::<Vec<_>>());
        assert_eq!(event["detail"], json!("f20: 20\nf21: 21\nf22: 22"));

        let mut stack = Map::new();
        stack.insert("stack".into(), json!("s".repeat(5000)));
        let detail = alarm_event("id-3", "client error", &stack)["detail"].as_str().unwrap().to_string();
        assert_eq!(detail, format!("stack: {}…", "s".repeat(3992)));
        assert_eq!(
            alarm_event("id-4", "m", &Map::new()),
            json!({ "id": "id-4", "kind": "log.error", "severity": "error", "threshold": ">0", "title": "m", "key": "m", "fields": {} })
        );
    }

    fn outbox(queue_bytes_max: usize) -> Outbox {
        Outbox::new(MonitorEvents { url: "http://127.0.0.1:1/events".into(), token: "t".into() }, Some("http://127.0.0.1:1/hook".into()), queue_bytes_max)
    }

    fn pending(event_bytes: usize) -> Pending {
        Pending { message: "m".into(), threshold: EVERY_EVENT, event: "e".repeat(event_bytes), webhook_body: Some("w".repeat(9)) }
    }

    /// An alarm whose event the monitor alarms on only once more than 20 of its key came within an hour.
    fn quiet(event_bytes: usize) -> Pending {
        Pending { threshold: ">20/1h", ..pending(event_bytes) }
    }

    #[test]
    fn queues_alarms_up_to_its_size_then_hands_them_back() {
        let outbox = outbox(300);
        let now = Instant::now();
        // 100 bytes each: the message, the event and the webhook message.
        assert_eq!(outbox.admit(pending(90), now), Admitted::Queued { start: true });
        assert_eq!(outbox.admit(pending(90), now), Admitted::Queued { start: false });
        assert_eq!(outbox.admit(pending(90), now), Admitted::Queued { start: false });
        assert_eq!(outbox.admit(pending(90), now), Admitted::FallBack(pending(90)));
        assert_eq!(outbox.take_batch().len(), 3);
        assert_eq!(outbox.admit(pending(90), now), Admitted::Queued { start: false });
        assert_eq!(outbox.take_batch().len(), 1);
        // Nothing left: the pushing task stops, and the next alarm starts another.
        assert!(outbox.take_batch().is_empty());
        assert_eq!(outbox.admit(pending(90), now), Admitted::Queued { start: true });
    }

    #[test]
    fn pushes_at_most_fifty_events_and_64_kib_at_once() {
        let outbox = outbox(10 * 1024 * 1024);
        let now = Instant::now();
        for _ in 0..60 {
            outbox.admit(pending(10), now);
        }
        assert_eq!(outbox.take_batch().len(), 50);
        assert_eq!(outbox.take_batch().len(), 10);
        // `[` and 32 events of 2,047 bytes, each followed by `,` or `]`, are 65,537 bytes; 31 fit in 64 KiB.
        for _ in 0..40 {
            outbox.admit(pending(2047), now);
        }
        assert_eq!(outbox.take_batch().len(), 31);
        assert_eq!(outbox.take_batch().len(), 9);
        // One event over 64 KiB still goes, alone, for the monitor to refuse and the webhook to take.
        outbox.admit(pending(70_000), now);
        outbox.admit(pending(10), now);
        assert_eq!(outbox.take_batch().len(), 1);
        assert_eq!(outbox.take_batch().len(), 1);
    }

    #[test]
    fn during_a_hold_alarms_on_every_event_go_to_the_webhook_and_the_others_are_dropped_and_counted() {
        let outbox = outbox(10 * 1024);
        let now = Instant::now();
        outbox.admit(pending(10), now);
        outbox.admit(quiet(10), now);
        let refused = outbox.take_batch();
        outbox.admit(quiet(11), now);
        outbox.admit(pending(11), now);
        // Of the refused two and the two waiting, those whose threshold is `>0` come back; the others are dropped.
        assert_eq!(outbox.hold(Duration::from_secs(2), refused, now), (vec![pending(10), pending(11)], Some(2)));
        assert!(outbox.take_batch().is_empty());
        assert_eq!(outbox.admit(pending(12), now + Duration::from_millis(1999)), Admitted::FallBack(pending(12)));
        // Counted, and not logged: the count of two was a moment ago.
        assert_eq!(outbox.admit(quiet(12), now + Duration::from_millis(1999)), Admitted::Dropped(None));
        assert_eq!(outbox.admit(quiet(12), now + Duration::from_secs(2)), Admitted::Queued { start: true });
        let refused = outbox.take_batch();
        outbox.admit(quiet(13), now + Duration::from_secs(3));
        // The refused one and the one waiting, still within the minute.
        assert_eq!(outbox.hold(Duration::from_secs(120), refused, now + Duration::from_secs(3)), (vec![], None));
        assert_eq!(outbox.admit(quiet(14), now + Duration::from_secs(59)), Admitted::Dropped(None));
        // A minute after the last count: everything since, this one included.
        assert_eq!(outbox.admit(quiet(15), now + Duration::from_secs(60)), Admitted::Dropped(Some(5)));
    }

    #[test]
    fn holds_for_the_seconds_retry_after_gives() {
        assert_eq!(hold_for(Some("2")), Duration::from_secs(2));
        assert_eq!(hold_for(Some(" 30 ")), Duration::from_secs(30));
        assert_eq!(hold_for(Some("0")), Duration::from_secs(1));
        assert_eq!(hold_for(Some("86400")), Duration::from_secs(600));
        assert_eq!(hold_for(Some("Wed, 09 Dec 2026 21:00:00 GMT")), Duration::from_secs(60));
        assert_eq!(hold_for(None), Duration::from_secs(60));
    }
}
