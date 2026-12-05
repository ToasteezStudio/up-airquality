//! Console -> device requests: ring LED settings, night mode, time zone and
//! locate.
//!
//! The sensor only takes settings from its console, over the WebSocket it
//! opened to us. Each live connection registers here under its sensor id;
//! [`Controls::send`] hands a request to that connection and waits for the
//! sensor's response.
//!
//! Only these requests are exposed. Others the firmware accepts
//! (`changeUserPassword`, `factoryReset`, `updateFirmware`, `sshService`, ...)
//! are deliberately not reachable from here.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// How long to wait for the sensor to answer one request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the locate request blinks the status LED.
const LOCATE_MS: u64 = 10_000;

/// `setConfig` answers with this error code even when it applies the change
/// (seen on firmware 1.0.12 and 1.0.19, `"error": " [195]"`), so it counts as
/// success for that action only.
const SET_CONFIG_APPLIED: i64 = -61;

/// What the ring LED shows. Values are the firmware's `ringLedMetric` indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingMetric {
    Co2 = 0,
    Aqi = 1,
}

impl RingMetric {
    pub const ALL: [RingMetric; 2] = [RingMetric::Co2, RingMetric::Aqi];

    /// The label used on MQTT and in Home Assistant.
    pub fn label(self) -> &'static str {
        match self {
            RingMetric::Co2 => "CO2",
            RingMetric::Aqi => "AQI",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.label() == s.trim())
    }
}

/// A time of day in the sensor's local time, written `H:MM` as the firmware
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayTime(u16);

impl DayTime {
    pub fn new(hour: u16, minute: u16) -> Option<Self> {
        (hour < 24 && minute < 60).then_some(Self(hour * 60 + minute))
    }

    /// Parse `H:MM` or `HH:MM`.
    pub fn parse(s: &str) -> Option<Self> {
        let (h, m) = s.trim().split_once(':')?;
        let digits = |p: &str| p.bytes().all(|b| b.is_ascii_digit());
        if !(1..=2).contains(&h.len()) || m.len() != 2 || !digits(h) || !digits(m) {
            return None;
        }
        Self::new(h.parse().ok()?, m.parse().ok()?)
    }
}

impl fmt::Display for DayTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{:02}", self.0 / 60, self.0 % 60)
    }
}

/// Night mode: between `start` and `end` the ring LED runs at `brightness`.
/// The times are the sensor's local time, so it needs [`Command::Timezone`]
/// and a set clock (see `timeSync` in docs/PROTOCOL.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NightMode {
    pub enabled: bool,
    pub start: DayTime,
    pub end: DayTime,
    /// 0-100 %.
    pub brightness: u8,
}

impl Default for NightMode {
    /// Off, 22:00-6:00 at 10 % (the firmware's own example).
    fn default() -> Self {
        Self {
            enabled: false,
            start: DayTime(22 * 60),
            end: DayTime(6 * 60),
            brightness: 10,
        }
    }
}

impl NightMode {
    pub fn to_json(self) -> Value {
        json!({
            "enabled": self.enabled,
            "start": self.start.to_string(),
            "end": self.end.to_string(),
            "brightness": self.brightness,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            enabled: v.get("enabled")?.as_bool()?,
            start: DayTime::parse(v.get("start")?.as_str()?)?,
            end: DayTime::parse(v.get("end")?.as_str()?)?,
            brightness: u8::try_from(v.get("brightness")?.as_u64()?)
                .ok()
                .filter(|b| *b <= 100)?,
        })
    }
}

/// A command for one sensor.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    /// Ring LED brightness, 0-100 %.
    RingBrightness(u8),
    RingMetric(RingMetric),
    /// All four night mode settings, sent together.
    NightMode(NightMode),
    /// The sensor's UTC offset in minutes, DST included (night mode runs on
    /// local time; the sensor has no time zone rules of its own).
    Timezone(i32),
    /// Blink the status LED for a few seconds.
    Locate,
}

impl Command {
    /// The device request: (action, body).
    pub fn request(self) -> (&'static str, Value) {
        match self {
            Command::RingBrightness(b) => ("setConfig", json!({ "ringLedBrightness": b })),
            Command::RingMetric(m) => ("setConfig", json!({ "ringLedMetric": m as u8 })),
            Command::NightMode(n) => (
                "setConfig",
                json!({
                    "nightModeEnabled": n.enabled,
                    "nightModeStartTime": n.start.to_string(),
                    "nightModeEndTime": n.end.to_string(),
                    "nightModeBrightness": n.brightness,
                }),
            ),
            Command::Timezone(minutes) => (
                "setConfig",
                json!({ "timezoneMinute": minutes, "timezoneDst": 0 }),
            ),
            Command::Locate => (
                "locate",
                json!({ "isIndicatorEnabled": true, "duration": LOCATE_MS }),
            ),
        }
    }
}

/// Parse a brightness payload. Home Assistant sends numbers as text, possibly
/// with a fraction ("40" or "40.0").
pub fn parse_brightness(payload: &str) -> Option<u8> {
    let v: f64 = payload.trim().parse().ok()?;
    (0.0..=100.0).contains(&v).then(|| v.round() as u8)
}

/// Whether the sensor accepted a request, judged from its response head.
pub fn accepted(action: &str, head: &Value) -> bool {
    match head.get("errorCode").and_then(Value::as_i64) {
        None | Some(0) => true,
        Some(SET_CONFIG_APPLIED) => action == "setConfig",
        Some(_) => false,
    }
}

/// One request handed to a sensor's connection task.
pub struct Request {
    pub action: &'static str,
    pub body: Value,
    /// Receives the sensor's response head, or an error.
    pub reply: oneshot::Sender<Result<Value>>,
}

/// Live sensor connections that can take requests, by sensor id.
#[derive(Default)]
pub struct Controls {
    links: Mutex<BTreeMap<String, mpsc::Sender<Request>>>,
}

impl Controls {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the connection for `id`, replacing an older one (the sensor
    /// reconnected). The connection task reads requests from the receiver.
    pub fn register(&self, id: &str) -> mpsc::Receiver<Request> {
        let (tx, rx) = mpsc::channel(8);
        self.links.lock().unwrap().insert(id.to_string(), tx);
        rx
    }

    /// Forget `id`, unless a newer connection has registered since.
    pub fn unregister(&self, id: &str) {
        let mut links = self.links.lock().unwrap();
        if links.get(id).is_some_and(|tx| tx.is_closed()) {
            links.remove(id);
        }
    }

    pub fn is_connected(&self, id: &str) -> bool {
        self.links
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|tx| !tx.is_closed())
    }

    /// Send `cmd` to sensor `id` and wait for it to be accepted. The timeout
    /// covers queueing as well as the sensor's answer.
    pub async fn send(&self, id: &str, cmd: Command) -> Result<()> {
        let (action, body) = cmd.request();
        let head = tokio::time::timeout(REQUEST_TIMEOUT, self.request(id, action, body))
            .await
            .with_context(|| format!("no response from sensor {id} to {action}"))??;
        if !accepted(action, &head) {
            bail!(
                "sensor {id} rejected {action}: {} {}",
                head.get("errorCode").unwrap_or(&Value::Null),
                head.get("error").unwrap_or(&Value::Null)
            );
        }
        Ok(())
    }

    /// Hand one request to the connection for `id` and wait for the response head.
    async fn request(&self, id: &str, action: &'static str, body: Value) -> Result<Value> {
        let tx = self
            .links
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .with_context(|| format!("sensor {id} is not connected"))?;
        let (reply, rx) = oneshot::channel();
        tx.send(Request {
            action,
            body,
            reply,
        })
        .await
        .ok()
        .with_context(|| format!("sensor {id} disconnected"))?;
        rx.await
            .with_context(|| format!("sensor {id} disconnected before answering"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_brightness() {
        assert_eq!(parse_brightness("40"), Some(40));
        assert_eq!(parse_brightness(" 40.0 "), Some(40));
        assert_eq!(parse_brightness("0"), Some(0));
        assert_eq!(parse_brightness("100"), Some(100));
        assert_eq!(parse_brightness("99.6"), Some(100));
        for bad in ["", "-1", "101", "abc", "NaN", "inf"] {
            assert_eq!(parse_brightness(bad), None, "{bad}");
        }
    }

    #[test]
    fn ring_metric_labels_roundtrip() {
        for m in RingMetric::ALL {
            assert_eq!(RingMetric::from_label(m.label()), Some(m));
        }
        assert_eq!(RingMetric::from_label("co2"), None);
        assert_eq!(
            Command::RingMetric(RingMetric::Aqi).request().1["ringLedMetric"],
            1
        );
    }

    #[test]
    fn requests() {
        let (action, body) = Command::RingBrightness(40).request();
        assert_eq!(action, "setConfig");
        assert_eq!(body, json!({ "ringLedBrightness": 40 }));
        let (action, body) = Command::Locate.request();
        assert_eq!(action, "locate");
        assert_eq!(body["isIndicatorEnabled"], true);
    }

    #[test]
    fn parses_day_times() {
        assert_eq!(DayTime::parse("22:00"), DayTime::new(22, 0));
        assert_eq!(DayTime::parse(" 6:05 "), DayTime::new(6, 5));
        assert_eq!(DayTime::parse("06:05").unwrap().to_string(), "6:05");
        assert_eq!(DayTime::parse("0:00").unwrap().to_string(), "0:00");
        for bad in [
            "", "24:00", "7:60", "7", "7:5", "+7:05", "123:00", "7:05:00", "a:00",
        ] {
            assert_eq!(DayTime::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn night_mode_requests() {
        let n = NightMode {
            enabled: true,
            start: DayTime::new(22, 30).unwrap(),
            end: DayTime::new(6, 0).unwrap(),
            brightness: 5,
        };
        assert_eq!(
            Command::NightMode(n).request(),
            (
                "setConfig",
                json!({
                    "nightModeEnabled": true,
                    "nightModeStartTime": "22:30",
                    "nightModeEndTime": "6:00",
                    "nightModeBrightness": 5,
                })
            )
        );
        assert_eq!(NightMode::from_json(&n.to_json()), Some(n));
        assert_eq!(NightMode::from_json(&json!({ "enabled": true })), None);
        let mut v = n.to_json();
        v["brightness"] = json!(101);
        assert_eq!(NightMode::from_json(&v), None);
        assert_eq!(
            Command::Timezone(-300).request().1,
            json!({ "timezoneMinute": -300, "timezoneDst": 0 })
        );
    }

    #[test]
    fn judges_responses() {
        assert!(accepted("locate", &json!({ "errorCode": 0 })));
        assert!(accepted("locate", &json!({})));
        assert!(accepted("setConfig", &json!({ "errorCode": -61 })));
        assert!(!accepted("locate", &json!({ "errorCode": -61 })));
        assert!(!accepted("setConfig", &json!({ "errorCode": -1 })));
    }

    #[tokio::test]
    async fn routes_to_the_connected_sensor() {
        let controls = std::sync::Arc::new(Controls::new());
        assert!(controls.send("AA", Command::Locate).await.is_err());

        let mut rx = controls.register("AA");
        assert!(controls.is_connected("AA"));
        let c = controls.clone();
        let sent = tokio::spawn(async move { c.send("AA", Command::RingBrightness(5)).await });
        let req = rx.recv().await.unwrap();
        assert_eq!(req.action, "setConfig");
        req.reply.send(Ok(json!({ "errorCode": -61 }))).unwrap();
        sent.await.unwrap().unwrap();

        let c = controls.clone();
        let sent = tokio::spawn(async move { c.send("AA", Command::Locate).await });
        let req = rx.recv().await.unwrap();
        req.reply.send(Ok(json!({ "errorCode": -5 }))).unwrap();
        assert!(sent.await.unwrap().is_err());

        // A reconnect replaces the link; the old connection's cleanup must
        // not remove the new one.
        let _new = controls.register("AA");
        drop(rx);
        controls.unregister("AA");
        assert!(controls.is_connected("AA"));
    }
}
