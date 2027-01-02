//! Single multiplexed Server-Sent Events (SSE) state stream for the Web Hub (`FEAT-P-BOOT` / Wave P).
//!
//! Replaces the Web Hub's five independent polling loops (`/api/hub/state`, `/api/phones`,
//! `/api/hub/pools`, `/api/hub/aot`, and per-phone logs/net/state polls) with one persistent,
//! content-deduplicated, `Last-Event-ID`-resumable SSE channel (`GET /api/hub/events`).
//!
//! Pure standard-library + `serde_json` + `sha2` implementation so it compiles and tests cleanly
//! on both Linux and Windows without extra crate dependencies.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Maximum concurrent SSE hub subscribers (bounds thread/FD usage against DoS).
pub const MAX_SUBSCRIBERS: usize = 64;
/// Default bounded replay history kept for `Last-Event-ID` reconnects.
pub const DEFAULT_HISTORY_CAP: usize = 256;
/// Default SSE proxy keepalive interval (beats cloudflared's 100 s idle cutoff).
pub const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(15);
/// Default client reconnect retry hint sent in SSE frames (ms).
pub const DEFAULT_RETRY_MS: u64 = 2000;

/// Multiplexed channels carried over the single `/api/hub/events` stream.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "device", rename_all = "snake_case")]
pub enum SseChannel {
    /// Global hub metadata, host limits, update state (`/api/hub/state`).
    HubState,
    /// All simulator phones summary (`/api/phones`).
    Phones,
    /// Warm device pools and leases (`/api/hub/pools`).
    Pools,
    /// AOT translation progress and status (`/api/hub/aot`).
    Aot,
    /// Single-device runtime/orientation/hinge state.
    DeviceState(String),
    /// Incremental device/app log lines.
    DeviceLogs(String),
    /// Incremental network capture entries.
    DeviceNet(String),
}

impl SseChannel {
    /// Canonical SSE `event:` wire name.
    pub fn event_name(&self) -> String {
        match self {
            SseChannel::HubState => "hub.state".into(),
            SseChannel::Phones => "phones".into(),
            SseChannel::Pools => "pools".into(),
            SseChannel::Aot => "aot".into(),
            SseChannel::DeviceState(_) => "device.state".into(),
            SseChannel::DeviceLogs(_) => "device.logs".into(),
            SseChannel::DeviceNet(_) => "device.net".into(),
        }
    }

    /// Channel group name used for `?channels=hub.state,phones,pools` filtering.
    pub fn group_key(&self) -> &'static str {
        match self {
            SseChannel::HubState => "hub.state",
            SseChannel::Phones => "phones",
            SseChannel::Pools => "pools",
            SseChannel::Aot => "aot",
            SseChannel::DeviceState(_) => "device.state",
            SseChannel::DeviceLogs(_) => "device.logs",
            SseChannel::DeviceNet(_) => "device.net",
        }
    }

    /// Target device id if this is a per-device channel.
    pub fn device_id(&self) -> Option<&str> {
        match self {
            SseChannel::DeviceState(d) | SseChannel::DeviceLogs(d) | SseChannel::DeviceNet(d) => {
                Some(d.as_str())
            }
            _ => None,
        }
    }
}

/// Filter applied to an individual SSE subscription (e.g. from query params `?channels=...&phone=...`).
#[derive(Clone, Debug, Default)]
pub struct SseFilter {
    /// Allowed channel group keys (`"hub.state"`, `"phones"`, `"pools"`, `"aot"`, `"device.state"`, ...).
    /// Empty means all channels.
    pub channels: HashSet<String>,
    /// Optional device id restriction (only events for this device + global channels pass).
    pub phone: Option<String>,
}

impl SseFilter {
    /// Parses a comma-separated `channels` query parameter and optional `phone` id.
    pub fn from_query(channels_csv: Option<&str>, phone: Option<&str>) -> Self {
        let channels = channels_csv
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let phone = phone
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self { channels, phone }
    }

    pub fn matches(&self, ch: &SseChannel) -> bool {
        if !self.channels.is_empty() && !self.channels.contains(ch.group_key()) {
            return false;
        }
        if let (Some(want), Some(actual)) = (self.phone.as_deref(), ch.device_id()) {
            if want != actual {
                return false;
            }
        }
        true
    }
}

/// One multiplexed SSE event frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SseEvent {
    pub id: u64,
    pub channel: SseChannel,
    pub data: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_ms: Option<u64>,
}

/// Strips CR/LF/NUL from SSE header/event names so user-controlled strings can never split frames.
fn sanitize_sse_field(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
        .collect()
}

impl SseEvent {
    /// Serializes this event into WHATWG Server-Sent Events wire format.
    pub fn format_wire(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("id: {}\n", self.id));
        let ev = sanitize_sse_field(&self.channel.event_name());
        out.push_str(&format!("event: {ev}\n"));
        if let Some(ms) = self.retry_ms {
            out.push_str(&format!("retry: {ms}\n"));
        }
        let payload = if let Some(dev) = self.channel.device_id() {
            serde_json::json!({
                "device": dev,
                "payload": self.data,
            })
            .to_string()
        } else {
            self.data.to_string()
        };
        for line in payload.split('\n') {
            let clean = line.trim_end_matches('\r');
            out.push_str("data: ");
            out.push_str(clean);
            out.push('\n');
        }
        out.push('\n');
        out
    }
}

/// HTTP/1.1 response header block for an SSE endpoint.
pub fn http_response_headers(extra_headers: &[(&str, &str)]) -> String {
    let mut h = String::from(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache, no-transform\r\n\
         Connection: keep-alive\r\n\
         X-Accel-Buffering: no\r\n",
    );
    for (k, v) in extra_headers {
        let ks = sanitize_sse_field(k);
        let vs = sanitize_sse_field(v);
        if !ks.is_empty() {
            h.push_str(&format!("{ks}: {vs}\r\n"));
        }
    }
    h.push_str("\r\n");
    h
}

/// Keepalive comment frame (invisible to `EventSource` listeners, keeps tunnels open).
pub const KEEPALIVE_FRAME: &str = ": keepalive\n\n";

struct HubInner {
    history: VecDeque<SseEvent>,
    history_cap: usize,
    /// Latest full snapshot per channel for instant initial sync when a client connects fresh
    /// or reconnects with an evicted `Last-Event-ID`.
    latest: HashMap<SseChannel, (SseEvent, [u8; 32])>,
    closed: bool,
}

/// Thread-safe multiplexed SSE state broker shared by the Web Hub server.
pub struct SseHub {
    next_id: AtomicU64,
    subscribers: AtomicUsize,
    max_subscribers: usize,
    inner: Mutex<HubInner>,
    cv: Condvar,
}

impl Default for SseHub {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_CAP, MAX_SUBSCRIBERS)
    }
}

impl SseHub {
    pub fn new(history_cap: usize, max_subscribers: usize) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            subscribers: AtomicUsize::new(0),
            max_subscribers: max_subscribers.max(1),
            inner: Mutex::new(HubInner {
                history: VecDeque::with_capacity(history_cap.min(1024)),
                history_cap: history_cap.max(1),
                latest: HashMap::new(),
                closed: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Publishes `data` on `channel`.
    ///
    /// When `dedup == true` (the default for state channels like `HubState`/`Phones`/`Pools`/`Aot`),
    /// identical consecutive payloads on the same channel are suppressed (`Ok(None)`) so unchanged
    /// state emits zero bytes over the wire. Returns `Some(event_id)` when emitted.
    pub fn publish(&self, channel: SseChannel, data: Value, dedup: bool) -> Option<u64> {
        let digest: [u8; 32] = {
            let bytes = data.to_string();
            let mut h = Sha256::new();
            h.update(bytes.as_bytes());
            h.finalize().into()
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed {
            return None;
        }
        if dedup {
            if let Some((_, prev_hash)) = guard.latest.get(&channel) {
                if *prev_hash == digest {
                    return None;
                }
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::AcqRel);
        let ev = SseEvent {
            id,
            channel: channel.clone(),
            data,
            retry_ms: None,
        };
        guard.latest.insert(channel, (ev.clone(), digest));
        if guard.history.len() >= guard.history_cap {
            guard.history.pop_front();
        }
        guard.history.push_back(ev);
        self.cv.notify_all();
        Some(id)
    }

    /// Convenience wrapper for state channels (always deduplicated).
    pub fn publish_state(&self, channel: SseChannel, data: Value) -> Option<u64> {
        self.publish(channel, data, true)
    }

    /// Convenience wrapper for append-only event channels like logs/net (never deduplicated).
    pub fn publish_stream(&self, channel: SseChannel, data: Value) -> Option<u64> {
        self.publish(channel, data, false)
    }

    /// Active subscriber count.
    pub fn subscriber_count(&self) -> usize {
        self.subscribers.load(Ordering::Acquire)
    }

    /// Latest event id published so far (0 if none).
    pub fn current_id(&self) -> u64 {
        self.next_id.load(Ordering::Acquire).saturating_sub(1)
    }

    /// Opens a new subscription, optionally resuming from `last_event_id`.
    /// Fails if `MAX_SUBSCRIBERS` is already reached or the hub is shut down.
    pub fn subscribe(
        self: &Arc<Self>,
        last_event_id: Option<u64>,
        filter: SseFilter,
    ) -> Result<SseSubscription, &'static str> {
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err("sse hub shut down");
            }
        }
        // Atomic CAS loop enforcing MAX_SUBSCRIBERS without TOCTOU races.
        loop {
            let cur = self.subscribers.load(Ordering::Acquire);
            if cur >= self.max_subscribers {
                return Err("too many concurrent SSE subscribers");
            }
            if self
                .subscribers
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }

        // Compute initial catch-up backlog and starting cursor.
        let (initial_backlog, cursor) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let oldest_id = guard.history.front().map(|e| e.id);
            let newest_id = guard.history.back().map(|e| e.id).unwrap_or(0);
            match last_event_id {
                Some(last) if oldest_id.is_some_and(|old| last + 1 >= old) => {
                    let missed: Vec<SseEvent> = guard
                        .history
                        .iter()
                        .filter(|e| e.id > last && filter.matches(&e.channel))
                        .cloned()
                        .collect();
                    (missed, newest_id.max(last))
                }
                _ => {
                    // Fresh connection or evicted Last-Event-ID: deliver latest snapshot of each matching channel.
                    let mut snap: Vec<SseEvent> = guard
                        .latest
                        .values()
                        .filter(|(e, _)| filter.matches(&e.channel))
                        .map(|(e, _)| e.clone())
                        .collect();
                    snap.sort_by_key(|e| e.id);
                    if let Some(first) = snap.first_mut() {
                        first.retry_ms = Some(DEFAULT_RETRY_MS);
                    }
                    (snap, newest_id)
                }
            }
        };

        Ok(SseSubscription {
            hub: Arc::clone(self),
            cursor,
            filter,
            pending: VecDeque::from(initial_backlog),
        })
    }

    /// Shuts down the hub, waking all blocked subscribers cleanly.
    pub fn shutdown(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        self.cv.notify_all();
    }
}

/// Outcome of polling an `SseSubscription`.
#[derive(Debug)]
pub enum PollResult {
    Events(Vec<SseEvent>),
    Keepalive,
    Closed,
}

/// RAII subscription handle to an [`SseHub`]. Automatically releases its subscriber slot on `Drop`.
pub struct SseSubscription {
    hub: Arc<SseHub>,
    cursor: u64,
    filter: SseFilter,
    pending: VecDeque<SseEvent>,
}

impl Drop for SseSubscription {
    fn drop(&mut self) {
        self.hub.subscribers.fetch_sub(1, Ordering::AcqRel);
    }
}

impl SseSubscription {
    /// Waits up to `timeout` for the next batch of matching events (or returns immediately if queued).
    pub fn next_batch(&mut self, timeout: Duration) -> PollResult {
        if !self.pending.is_empty() {
            return PollResult::Events(self.pending.drain(..).collect());
        }
        let deadline = Instant::now() + timeout;
        let mut guard = self.hub.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let mut batch: Vec<SseEvent> = guard
                .history
                .iter()
                .filter(|e| e.id > self.cursor && self.filter.matches(&e.channel))
                .cloned()
                .collect();
            if let Some(newest) = guard.history.back() {
                if newest.id > self.cursor {
                    self.cursor = newest.id;
                }
            }
            if !batch.is_empty() {
                batch.sort_by_key(|e| e.id);
                return PollResult::Events(batch);
            }
            if guard.closed {
                return PollResult::Closed;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return PollResult::Keepalive;
            }
            let (g, wait_res) = self
                .hub
                .cv
                .wait_timeout(guard, left)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if wait_res.timed_out() && guard.history.back().is_none_or(|e| e.id <= self.cursor) {
                if guard.closed {
                    return PollResult::Closed;
                }
                return PollResult::Keepalive;
            }
        }
    }

    /// Streams HTTP SSE headers and events to `writer` until `stop` becomes true, the hub closes,
    /// or the client disconnects (`writer` returns an error).
    pub fn stream_to_writer(
        &mut self,
        writer: &mut impl Write,
        keepalive: Duration,
        stop: &AtomicBool,
        extra_headers: &[(&str, &str)],
    ) -> std::io::Result<usize> {
        writer.write_all(http_response_headers(extra_headers).as_bytes())?;
        writer.flush()?;
        let mut sent = 0usize;
        while !stop.load(Ordering::Acquire) {
            match self.next_batch(keepalive) {
                PollResult::Events(events) => {
                    for ev in events {
                        writer.write_all(ev.format_wire().as_bytes())?;
                        sent += 1;
                    }
                    writer.flush()?;
                }
                PollResult::Keepalive => {
                    writer.write_all(KEEPALIVE_FRAME.as_bytes())?;
                    writer.flush()?;
                }
                PollResult::Closed => break,
            }
        }
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_format_sanitizes_fields_and_wraps_device_payloads() {
        let ev = SseEvent {
            id: 42,
            channel: SseChannel::DeviceState("phone-1".into()),
            data: json!({"running": true, "hinge": 180}),
            retry_ms: Some(2000),
        };
        let wire = ev.format_wire();
        assert!(wire.starts_with("id: 42\nevent: device.state\nretry: 2000\ndata: "));
        assert!(wire.ends_with("\n\n"));
        let data_line = wire
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .unwrap();
        let parsed: Value = serde_json::from_str(data_line).unwrap();
        assert_eq!(parsed["device"], "phone-1");
        assert_eq!(parsed["payload"]["running"], true);

        let hdrs = http_response_headers(&[("X-Custom\r\nInject", "ok\r\nSet-Cookie: bad")]);
        assert!(hdrs.contains("text/event-stream"));
        assert!(!hdrs.contains("\r\nSet-Cookie:"));
    }

    #[test]
    fn state_deduplication_and_last_event_id_replay() {
        let hub = Arc::new(SseHub::new(16, 4));
        let id1 = hub
            .publish_state(SseChannel::Phones, json!([{"id": "p1", "state": "off"}]))
            .unwrap();
        // Identical payload must be deduplicated (0 bytes emitted).
        assert_eq!(
            hub.publish_state(SseChannel::Phones, json!([{"id": "p1", "state": "off"}])),
            None
        );
        let id2 = hub
            .publish_state(SseChannel::Phones, json!([{"id": "p1", "state": "running"}]))
            .unwrap();
        assert!(id2 > id1);
        let id3 = hub
            .publish_state(SseChannel::Pools, json!([{"pool": "ci", "free": 2}]))
            .unwrap();
        assert!(id3 > id2);

        // Resume from id1 -> receives id2 and id3 in order.
        let mut sub = hub.subscribe(Some(id1), SseFilter::default()).unwrap();
        let PollResult::Events(evs) = sub.next_batch(Duration::from_millis(50)) else {
            panic!("expected replay events");
        };
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].id, id2);
        assert_eq!(evs[1].id, id3);

        // Channel filter limits events strictly to `pools`.
        let filter = SseFilter::from_query(Some("pools"), None);
        let mut sub_pools = hub.subscribe(None, filter).unwrap();
        let PollResult::Events(pool_evs) = sub_pools.next_batch(Duration::from_millis(50)) else {
            panic!("expected initial pool snapshot");
        };
        assert_eq!(pool_evs.len(), 1);
        assert_eq!(pool_evs[0].channel, SseChannel::Pools);
        assert_eq!(pool_evs[0].retry_ms, Some(DEFAULT_RETRY_MS));
    }

    #[test]
    fn subscriber_limit_and_raii_release_and_live_wakeup() {
        let hub = Arc::new(SseHub::new(32, 2));
        let s1 = hub.subscribe(None, SseFilter::default()).unwrap();
        let s2 = hub.subscribe(None, SseFilter::default()).unwrap();
        assert_eq!(hub.subscriber_count(), 2);
        assert!(hub.subscribe(None, SseFilter::default()).is_err());
        drop(s1);
        assert_eq!(hub.subscriber_count(), 1);

        let mut s3 = hub
            .subscribe(None, SseFilter::from_query(Some("device.logs"), Some("dev-a")))
            .unwrap();
        let hub2 = Arc::clone(&hub);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            // Wrong device is filtered out; right device wakes subscriber immediately.
            hub2.publish_stream(SseChannel::DeviceLogs("dev-b".into()), json!("ignore"));
            hub2.publish_stream(SseChannel::DeviceLogs("dev-a".into()), json!("hello"));
        });
        let PollResult::Events(evs) = s3.next_batch(Duration::from_secs(2)) else {
            panic!("expected live wakeup event");
        };
        t.join().unwrap();
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].data, json!("hello"));
        drop(s2);
        drop(s3);
        assert_eq!(hub.subscriber_count(), 0);
    }

    #[test]
    fn stream_to_writer_emits_headers_events_and_stops_on_shutdown() {
        let hub = Arc::new(SseHub::new(16, 4));
        hub.publish_state(SseChannel::HubState, json!({"ok": true}));
        let mut sub = hub.subscribe(None, SseFilter::default()).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let hub2 = Arc::clone(&hub);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            hub2.publish_state(SseChannel::Aot, json!({"progress": 50}));
            std::thread::sleep(Duration::from_millis(20));
            hub2.shutdown();
        });
        let mut buf = Vec::new();
        let n = sub
            .stream_to_writer(&mut buf, Duration::from_secs(1), &stop, &[])
            .unwrap();
        t.join().unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert_eq!(n, 2);
        assert!(text.contains("Content-Type: text/event-stream"));
        assert!(text.contains("event: hub.state"));
        assert!(text.contains("event: aot"));
    }
}
