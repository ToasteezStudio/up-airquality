//! Optional MQTT publishing with Home Assistant MQTT Discovery. Each sensor
//! appears in Home Assistant as a device (keyed by its MAC) with one typed
//! entity per metric, with no YAML.
//!
//! Topics:
//!   up-airquality/status                       online / offline (retained, last will)
//!   up-airquality/<sensor>/state               latest reading as JSON (retained)
//!   up-airquality/<sensor>/connection          online / offline: sensor connected to us (retained)
//!   up-airquality/<sensor>/ring_brightness     ring LED brightness 0-100, last applied (retained)
//!   up-airquality/<sensor>/ring_metric         CO2 / AQI, what the ring shows, last applied (retained)
//!   up-airquality/<sensor>/night_mode          night mode as JSON, last applied (retained)
//!   up-airquality/<sensor>/<control>/set       commands: ring_brightness, ring_metric, night_mode,
//!                                              night_start, night_end, night_brightness, locate
//!   <prefix>/device/upaq_<sensor>/config       device discovery (retained)
//!
//! Discovery is re-sent after every (re)connect and whenever Home Assistant
//! announces itself with `online` on `<prefix>/status`. Like the Postgres
//! writer, this runs in its own task and never blocks the sensor connection.
//!
//! Commands go to the sensor through [`crate::control`]. The sensor never
//! reports its settings, so the last applied values are kept as retained
//! topics: they are read back from the broker at start and re-sent whenever
//! the sensor reconnects (for example after a power cut or a factory reset).
//!
//! Night mode runs on the sensor's clock in local time, so on every connect,
//! and whenever this host's UTC offset changes (DST), the sensor is also sent
//! the host's current UTC offset (from `TZ` or `/etc/localtime`).
//!
//! Plain `mqtt://` only for now: rumqttc 0.25's TLS support depends on a
//! rustls-webpki release with open advisories (see Cargo.toml).

use crate::control::{parse_brightness, Command, Controls, DayTime, NightMode, RingMetric};
use crate::model::Reading;
use anyhow::{bail, Context, Result};
use percent_encoding::percent_decode_str;
use rumqttc::{AsyncClient, Event, EventLoop, LastWill, MqttOptions, Packet, QoS, SubscribeFilter};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

/// Events for the publisher.
pub enum Msg {
    /// A reading from sensor `id`.
    Reading(String, Reading),
    /// Sensor `id` connected to the console (true) or left (false).
    Connection(String, bool),
}

/// Root of this program's own topics.
const BASE: &str = "up-airquality";
/// Entities go unavailable in Home Assistant when a sensor sends nothing for
/// this long (it normally reports every few seconds).
const EXPIRE_AFTER_SECS: u64 = 300;
/// Home Assistant writes the micro prefix as Greek mu (U+03BC); the micro
/// sign (U+00B5) is not an accepted unit.
const UGM3: &str = "\u{3bc}g/m\u{b3}";

/// Entities: reading field, name, Home Assistant device class, unit.
const ENTITIES: [(&str, &str, Option<&str>, Option<&str>); 12] = [
    ("aqi", "Air quality index", Some("aqi"), None),
    ("co2", "CO2", Some("carbon_dioxide"), Some("ppm")),
    ("pm1p0", "PM1", Some("pm1"), Some(UGM3)),
    ("pm2p5", "PM2.5", Some("pm25"), Some(UGM3)),
    ("pm4p0", "PM4", Some("pm4"), Some(UGM3)),
    ("pm10p0", "PM10", Some("pm10"), Some(UGM3)),
    (
        "temperature",
        "Temperature",
        Some("temperature"),
        Some("\u{b0}C"),
    ),
    ("humidity", "Humidity", Some("humidity"), Some("%")),
    (
        "tvoc",
        "Total VOC",
        Some("volatile_organic_compounds_parts"),
        Some("ppb"),
    ),
    // Sensirion's VOC/NOx indices and the vape index are unitless scores,
    // not concentrations, so no device class fits them.
    ("voc", "VOC index", None, None),
    ("nox", "NOx index", None, None),
    ("vape", "Vape index", None, None),
];

/// Control topic leaves (see the module docs).
const RING_BRIGHTNESS: &str = "ring_brightness";
const RING_METRIC: &str = "ring_metric";
const LOCATE: &str = "locate";
/// Retained night mode state, and the on/off command.
const NIGHT_MODE: &str = "night_mode";
const NIGHT_START: &str = "night_start";
const NIGHT_END: &str = "night_end";
const NIGHT_BRIGHTNESS: &str = "night_brightness";

/// What Home Assistant's text entity accepts for a night mode time.
const TIME_PATTERN: &str = "^([01]?[0-9]|2[0-3]):[0-5][0-9]$";

/// Work waiting for the command worker; more than this and new work is dropped.
const WORK_QUEUE: usize = 64;

/// A change asked for on a `/set` topic.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Change {
    RingBrightness(u8),
    RingMetric(RingMetric),
    NightEnabled(bool),
    NightStart(DayTime),
    NightEnd(DayTime),
    NightBrightness(u8),
    Locate,
}

/// Work for the command worker, handled one at a time in arrival order.
#[derive(Debug, PartialEq)]
enum Work {
    /// A setting stored on the broker, delivered when we subscribe. `id` is
    /// the sensor, if it has connected already.
    Saved {
        slug: String,
        id: Option<String>,
        setting: Command,
    },
    /// A command from MQTT.
    Change { id: String, change: Change },
    /// The sensor (re)connected: send it the time zone and saved settings.
    Connected(String),
    /// A reading arrived: resend the time zone if the UTC offset changed.
    Tick(String),
}

/// Settings a sensor has accepted. The sensor never reports them, so these
/// are also what is sent again when it reconnects.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Settings {
    brightness: Option<u8>,
    metric: Option<RingMetric>,
    night: Option<NightMode>,
}

impl Settings {
    /// Commands that re-apply these settings.
    fn commands(&self) -> Vec<Command> {
        let mut cmds = Vec::new();
        if let Some(b) = self.brightness {
            cmds.push(Command::RingBrightness(b));
        }
        if let Some(m) = self.metric {
            cmds.push(Command::RingMetric(m));
        }
        if let Some(n) = self.night {
            cmds.push(Command::NightMode(n));
        }
        cmds
    }

    /// The command for `change`. Night mode goes to the sensor as one block,
    /// so a change to one field is merged into the accepted night mode.
    fn command_for(&self, change: Change) -> Command {
        let night = |edit: &dyn Fn(&mut NightMode)| {
            let mut n = self.night.unwrap_or_default();
            edit(&mut n);
            Command::NightMode(n)
        };
        match change {
            Change::RingBrightness(b) => Command::RingBrightness(b),
            Change::RingMetric(m) => Command::RingMetric(m),
            Change::NightEnabled(on) => night(&|n| n.enabled = on),
            Change::NightStart(t) => night(&|n| n.start = t),
            Change::NightEnd(t) => night(&|n| n.end = t),
            Change::NightBrightness(b) => night(&|n| n.brightness = b),
            Change::Locate => Command::Locate,
        }
    }

    /// Record a setting the sensor accepted.
    fn record(&mut self, cmd: Command) {
        match cmd {
            Command::RingBrightness(b) => self.brightness = Some(b),
            Command::RingMetric(m) => self.metric = Some(m),
            Command::NightMode(n) => self.night = Some(n),
            Command::Timezone(_) | Command::Locate => {}
        }
    }

    /// Take a setting stored on the broker, unless this one is known already
    /// (then ours is newer). Returns whether it was taken.
    fn restore(&mut self, cmd: Command) -> bool {
        let known = match cmd {
            Command::RingBrightness(_) => self.brightness.is_some(),
            Command::RingMetric(_) => self.metric.is_some(),
            Command::NightMode(_) => self.night.is_some(),
            Command::Timezone(_) | Command::Locate => return false,
        };
        if !known {
            self.record(cmd);
        }
        !known
    }
}

/// The retained topic leaf and payload recording a command's new setting.
fn setting_state(cmd: Command) -> Option<(&'static str, String)> {
    match cmd {
        Command::RingBrightness(b) => Some((RING_BRIGHTNESS, b.to_string())),
        Command::RingMetric(m) => Some((RING_METRIC, m.label().to_string())),
        Command::NightMode(n) => Some((NIGHT_MODE, n.to_json().to_string())),
        Command::Timezone(_) | Command::Locate => None,
    }
}

/// A parsed `mqtt://` broker URL.
#[derive(Debug, PartialEq)]
struct Broker {
    host: String,
    port: u16,
    login: Option<(String, String)>,
}

fn parse_url(raw: &str) -> Result<Broker> {
    let u = url::Url::parse(raw).context("parsing MQTT URL")?;
    match u.scheme() {
        "mqtt" => {}
        "mqtts" => bail!(
            "mqtts:// (MQTT over TLS) is not supported yet; use mqtt:// with a \
             broker password on a network you trust"
        ),
        other => bail!("MQTT URL must start mqtt://, not {other}://"),
    }
    let host = u.host_str().context("MQTT URL has no host")?.to_string();
    let port = u.port().unwrap_or(1883);
    let decode = |s: &str| percent_decode_str(s).decode_utf8().map(|c| c.into_owned());
    let login = if u.username().is_empty() {
        None
    } else {
        Some((
            decode(u.username()).context("MQTT username")?,
            decode(u.password().unwrap_or("")).context("MQTT password")?,
        ))
    };
    Ok(Broker { host, port, login })
}

/// `upaq_<id>` with anything outside `[a-z0-9_]` replaced, as discovery
/// object ids must be `[a-zA-Z0-9_-]`.
fn slug(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

fn topic(id: &str, leaf: &str) -> String {
    format!("{BASE}/{}/{leaf}", slug(id))
}

fn state_topic(id: &str) -> String {
    topic(id, "state")
}

/// Split one of our own topics into (sensor slug, leaf, is a `/set` command).
fn parse_topic(topic: &str) -> Option<(&str, &str, bool)> {
    let rest = topic.strip_prefix(BASE)?.strip_prefix('/')?;
    let mut parts = rest.split('/');
    let (sensor, leaf) = (parts.next()?, parts.next()?);
    let set = match parts.next() {
        None => false,
        Some("set") => true,
        Some(_) => return None,
    };
    parts.next().is_none().then_some((sensor, leaf, set))
}

/// `aa:bb:cc:dd:ee:ff` when the sensor id is a MAC (12 hex digits).
fn mac(id: &str) -> Option<String> {
    (id.len() == 12 && id.chars().all(|c| c.is_ascii_hexdigit())).then(|| {
        id.as_bytes()
            .chunks(2)
            .map(|p| String::from_utf8_lossy(p).to_ascii_lowercase())
            .collect::<Vec<_>>()
            .join(":")
    })
}

/// Device-based discovery message for one sensor: (topic, payload).
fn discovery(prefix: &str, id: &str) -> (String, Value) {
    let object_id = format!("upaq_{}", slug(id));
    let short = if id.len() == 12 { &id[6..] } else { id };
    let mut device = json!({
        "identifiers": [object_id],
        "name": format!("UP-AirQuality {short}"),
        "manufacturer": "Ubiquiti",
        "model": "UP-AirQuality",
    });
    if let Some(mac) = mac(id) {
        device["connections"] = json!([["mac", mac]]);
    }
    let mut components = serde_json::Map::new();
    for (key, name, class, unit) in ENTITIES {
        let mut c = json!({
            "platform": "sensor",
            "unique_id": format!("{object_id}_{key}"),
            "name": name,
            "state_class": "measurement",
            "value_template": format!("{{{{ value_json.{key} }}}}"),
            "expire_after": EXPIRE_AFTER_SECS,
        });
        if let Some(class) = class {
            c["device_class"] = json!(class);
        }
        if let Some(unit) = unit {
            c["unit_of_measurement"] = json!(unit);
        }
        components.insert(key.to_string(), c);
    }
    // Controls only work while the sensor is connected to us.
    let available = json!([
        { "topic": format!("{BASE}/status") },
        { "topic": topic(id, "connection") },
    ]);
    components.insert(
        RING_BRIGHTNESS.to_string(),
        json!({
            "platform": "number",
            "unique_id": format!("{object_id}_{RING_BRIGHTNESS}"),
            "name": "Ring brightness",
            "icon": "mdi:brightness-6",
            "entity_category": "config",
            "min": 0,
            "max": 100,
            "step": 1,
            "mode": "slider",
            "unit_of_measurement": "%",
            "state_topic": topic(id, RING_BRIGHTNESS),
            "command_topic": topic(id, &format!("{RING_BRIGHTNESS}/set")),
            "availability": available,
            "availability_mode": "all",
        }),
    );
    components.insert(
        RING_METRIC.to_string(),
        json!({
            "platform": "select",
            "unique_id": format!("{object_id}_{RING_METRIC}"),
            "name": "Ring shows",
            "icon": "mdi:led-on",
            "entity_category": "config",
            "options": RingMetric::ALL.map(RingMetric::label),
            "state_topic": topic(id, RING_METRIC),
            "command_topic": topic(id, &format!("{RING_METRIC}/set")),
            "availability": available,
            "availability_mode": "all",
        }),
    );
    components.insert(
        LOCATE.to_string(),
        json!({
            "platform": "button",
            "unique_id": format!("{object_id}_{LOCATE}"),
            "name": "Locate",
            "icon": "mdi:crosshairs-gps",
            "entity_category": "config",
            "command_topic": topic(id, &format!("{LOCATE}/set")),
            "payload_press": "PRESS",
            "availability": available,
            "availability_mode": "all",
        }),
    );
    let night = |key: &str, platform: &str, name: &str, icon: &str, field: &str| {
        json!({
            "platform": platform,
            "unique_id": format!("{object_id}_{key}"),
            "name": name,
            "icon": icon,
            "entity_category": "config",
            "state_topic": topic(id, NIGHT_MODE),
            "value_template": format!("{{{{ value_json.{field} }}}}"),
            "command_topic": topic(id, &format!("{key}/set")),
            "availability": available,
            "availability_mode": "all",
        })
    };
    let mut c = night(
        NIGHT_MODE,
        "switch",
        "Night mode",
        "mdi:weather-night",
        "enabled",
    );
    c["value_template"] = json!("{{ 'ON' if value_json.enabled else 'OFF' }}");
    components.insert(NIGHT_MODE.to_string(), c);
    for (key, name, icon, field) in [
        (
            NIGHT_START,
            "Night mode start",
            "mdi:weather-sunset-down",
            "start",
        ),
        (NIGHT_END, "Night mode end", "mdi:weather-sunset-up", "end"),
    ] {
        let mut c = night(key, "text", name, icon, field);
        c["pattern"] = json!(TIME_PATTERN);
        c["min"] = json!(4);
        c["max"] = json!(5);
        components.insert(key.to_string(), c);
    }
    let mut c = night(
        NIGHT_BRIGHTNESS,
        "number",
        "Night mode brightness",
        "mdi:brightness-4",
        "brightness",
    );
    for (k, v) in [
        ("min", json!(0)),
        ("max", json!(100)),
        ("step", json!(1)),
        ("mode", json!("slider")),
        ("unit_of_measurement", json!("%")),
    ] {
        c[k] = v;
    }
    components.insert(NIGHT_BRIGHTNESS.to_string(), c);
    let payload = json!({
        "device": device,
        "origin": {
            "name": "up-airquality",
            "sw_version": env!("CARGO_PKG_VERSION"),
            "support_url": env!("CARGO_PKG_REPOSITORY"),
        },
        "availability": [{ "topic": format!("{BASE}/status") }],
        "state_topic": state_topic(id),
        "components": components,
    });
    (format!("{prefix}/device/{object_id}/config"), payload)
}

/// Start the publisher. Fails only on a malformed URL; broker outages are
/// retried in the background. Commands received over MQTT go to `controls`.
pub fn spawn(url: &str, prefix: String, controls: Arc<Controls>) -> Result<mpsc::Sender<Msg>> {
    let broker = parse_url(url)?;
    let client_id = format!(
        "up-airquality-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let mut opts = MqttOptions::new(client_id, broker.host.clone(), broker.port);
    opts.set_keep_alive(Duration::from_secs(30));
    // Discovery for one sensor is a few KiB; leave headroom.
    opts.set_max_packet_size(64 * 1024, 64 * 1024);
    opts.set_last_will(LastWill::new(
        format!("{BASE}/status"),
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    if let Some((user, pass)) = &broker.login {
        opts.set_credentials(user, pass);
    }
    tracing::info!(
        host = %broker.host, port = broker.port, %prefix,
        "publishing to MQTT with Home Assistant discovery"
    );
    let (client, eventloop) = AsyncClient::new(opts, 64);
    let (tx, rx) = mpsc::channel::<Msg>(256);
    tokio::spawn(run(client, eventloop, rx, prefix, controls));
    Ok(tx)
}

async fn run(
    client: AsyncClient,
    mut eventloop: EventLoop,
    mut rx: mpsc::Receiver<Msg>,
    prefix: String,
    controls: Arc<Controls>,
) {
    let ha_status = format!("{prefix}/status");
    let mut latest: BTreeMap<String, Reading> = BTreeMap::new();
    // Sensor ids by topic slug (commands arrive addressed by slug).
    let mut ids: BTreeMap<String, String> = BTreeMap::new();
    // One worker owns the sensors' settings and sends every command, so
    // commands reach the sensor in the order they arrived.
    let (work, queue) = mpsc::channel::<Work>(WORK_QUEUE);
    tokio::spawn(Worker::new(client.clone(), controls.clone()).run(queue));
    let mut backoff = Duration::from_secs(1);
    loop {
        tokio::select! {
            event = eventloop.poll() => match event {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    tracing::info!("connected to MQTT broker");
                    backoff = Duration::from_secs(1);
                    let connections = ids
                        .values()
                        .map(|id| (id.clone(), controls.is_connected(id)))
                        .collect();
                    tokio::spawn(on_connect(client.clone(), ha_status.clone(), connections));
                    for (id, reading) in &latest {
                        announce(&client, &prefix, id);
                        publish_state(&client, id, reading);
                    }
                }
                Ok(Event::Incoming(Packet::Publish(p)))
                    if p.topic == ha_status && p.payload.as_ref() == b"online" =>
                {
                    tracing::info!("Home Assistant came online; re-sending discovery");
                    for (id, reading) in &latest {
                        announce(&client, &prefix, id);
                        publish_state(&client, id, reading);
                    }
                }
                Ok(Event::Incoming(Packet::Publish(p))) => {
                    if let Some(w) = on_publish(&ids, &p.topic, &p.payload, p.retain) {
                        queue_work(&work, w);
                    }
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "MQTT connection failed; retrying in {backoff:?}");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            },
            msg = rx.recv() => match msg {
                Some(Msg::Reading(id, reading)) => {
                    if !latest.contains_key(&id) {
                        announce(&client, &prefix, &id);
                    }
                    publish_state(&client, &id, &reading);
                    ids.insert(slug(&id), id.clone());
                    // Dropped if the queue is full; the next reading retries.
                    let _ = work.try_send(Work::Tick(id.clone()));
                    latest.insert(id, reading);
                }
                Some(Msg::Connection(id, connected)) => {
                    // A state lost during a broker outage is restated on reconnect.
                    if let Err(e) = client.try_publish(topic(&id, "connection"), QoS::AtLeastOnce, true, online(connected)) {
                        tracing::debug!(error = %e, "MQTT connection state not queued");
                    }
                    ids.insert(slug(&id), id.clone());
                    if connected {
                        queue_work(&work, Work::Connected(id));
                    }
                }
                None => break,
            },
        }
    }
}

fn online(connected: bool) -> &'static str {
    if connected {
        "online"
    } else {
        "offline"
    }
}

/// After every broker (re)connect: mark the bridge online, subscribe (stored
/// settings before commands, so they are known first) and restate each
/// sensor's connection, which may have changed while the broker was away.
/// Awaited in its own task: the client's queue can still be full of readings
/// from the outage, and none of this may be dropped.
async fn on_connect(client: AsyncClient, ha_status: String, connections: Vec<(String, bool)>) {
    let result = async {
        client
            .publish(format!("{BASE}/status"), QoS::AtLeastOnce, true, "online")
            .await?;
        let filters = [RING_BRIGHTNESS, RING_METRIC, NIGHT_MODE, "+/set"]
            .map(|leaf| SubscribeFilter::new(format!("{BASE}/+/{leaf}"), QoS::AtLeastOnce));
        client.subscribe_many(filters).await?;
        client.subscribe(ha_status, QoS::AtLeastOnce).await?;
        for (id, connected) in connections {
            client
                .publish(
                    topic(&id, "connection"),
                    QoS::AtLeastOnce,
                    true,
                    online(connected),
                )
                .await?;
        }
        Ok::<_, rumqttc::ClientError>(())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, "MQTT setup after connect failed");
    }
}

/// Turn a message on one of our own topics into work: a stored setting
/// (delivered on subscribe) or a command.
fn on_publish(
    ids: &BTreeMap<String, String>,
    topic: &str,
    payload: &[u8],
    retain: bool,
) -> Option<Work> {
    let (sensor, leaf, set) = parse_topic(topic)?;
    let payload = String::from_utf8_lossy(payload);
    if !set {
        // Our own state updates come back with the retain flag clear; only a
        // stored value delivered on subscribe is news.
        if !retain {
            return None;
        }
        let setting = match leaf {
            RING_BRIGHTNESS => parse_brightness(&payload).map(Command::RingBrightness),
            RING_METRIC => RingMetric::from_label(&payload).map(Command::RingMetric),
            NIGHT_MODE => serde_json::from_str::<Value>(&payload)
                .ok()
                .and_then(|v| NightMode::from_json(&v))
                .map(Command::NightMode),
            _ => None,
        }?;
        return Some(Work::Saved {
            slug: sensor.to_string(),
            id: ids.get(sensor).cloned(),
            setting,
        });
    }
    if retain {
        // A retained command would replay on every reconnect.
        tracing::warn!(%topic, "ignoring retained command");
        return None;
    }
    let Some(id) = ids.get(sensor) else {
        tracing::warn!(%topic, "command for a sensor that has not connected");
        return None;
    };
    let change = match leaf {
        RING_BRIGHTNESS => parse_brightness(&payload).map(Change::RingBrightness),
        RING_METRIC => RingMetric::from_label(&payload).map(Change::RingMetric),
        NIGHT_MODE => parse_switch(&payload).map(Change::NightEnabled),
        NIGHT_START => DayTime::parse(&payload).map(Change::NightStart),
        NIGHT_END => DayTime::parse(&payload).map(Change::NightEnd),
        NIGHT_BRIGHTNESS => parse_brightness(&payload).map(Change::NightBrightness),
        // Not any payload: clearing a retained topic publishes an empty one.
        LOCATE => (payload == "PRESS").then_some(Change::Locate),
        _ => None,
    };
    let Some(change) = change else {
        tracing::warn!(%topic, %payload, "ignoring invalid command");
        return None;
    };
    Some(Work::Change {
        id: id.clone(),
        change,
    })
}

fn parse_switch(payload: &str) -> Option<bool> {
    match payload.trim() {
        "ON" => Some(true),
        "OFF" => Some(false),
        _ => None,
    }
}

/// This host's current UTC offset in minutes, DST included.
fn local_offset_minutes() -> i32 {
    jiff::ZonedDateTime::now().offset().seconds() / 60
}

fn queue_work(queue: &mpsc::Sender<Work>, work: Work) {
    if let Err(e) = queue.try_send(work) {
        tracing::warn!(error = %e, "command queue full; dropping");
    }
}

/// Owns the sensors' settings and sends every command, one at a time. A
/// setting is recorded only once the sensor accepts it, so a failed change is
/// neither shown in Home Assistant nor sent again on reconnect.
struct Worker {
    client: AsyncClient,
    controls: Arc<Controls>,
    /// Settings by sensor slug: accepted by the sensor, or stored on the broker.
    settings: BTreeMap<String, Settings>,
    /// UTC offset each sensor accepted, by sensor id.
    zones: BTreeMap<String, i32>,
}

impl Worker {
    fn new(client: AsyncClient, controls: Arc<Controls>) -> Self {
        Self {
            client,
            controls,
            settings: BTreeMap::new(),
            zones: BTreeMap::new(),
        }
    }

    async fn run(mut self, mut queue: mpsc::Receiver<Work>) {
        while let Some(work) = queue.recv().await {
            self.handle(work).await;
        }
    }

    async fn handle(&mut self, work: Work) {
        match work {
            Work::Saved { slug, id, setting } => {
                let taken = self.settings.entry(slug).or_default().restore(setting);
                // Stored, but read after the sensor connected: it missed the
                // re-apply on connect.
                if let Some(id) = id.filter(|id| taken && self.controls.is_connected(id)) {
                    self.send(&id, setting).await;
                }
            }
            Work::Change { id, change } => {
                let key = slug(&id);
                let cmd = self
                    .settings
                    .get(&key)
                    .copied()
                    .unwrap_or_default()
                    .command_for(change);
                if self.send(&id, cmd).await {
                    self.settings.entry(key).or_default().record(cmd);
                    if let Some((leaf, value)) = setting_state(cmd) {
                        let published = self
                            .client
                            .publish(topic(&id, leaf), QoS::AtLeastOnce, true, value)
                            .await;
                        if let Err(e) = published {
                            tracing::warn!(sensor = %id, error = %e, "setting not published");
                        }
                    }
                }
            }
            Work::Connected(id) => {
                self.zones.remove(&id);
                self.update_timezone(&id).await;
                let saved = self
                    .settings
                    .get(&slug(&id))
                    .map(Settings::commands)
                    .unwrap_or_default();
                if !saved.is_empty() {
                    tracing::info!(sensor = %id, "re-applying saved settings");
                }
                for cmd in saved {
                    self.send(&id, cmd).await;
                }
            }
            Work::Tick(id) => {
                let sent = self.zones.get(&id).copied();
                if self.controls.is_connected(&id) && sent != Some(local_offset_minutes()) {
                    if sent.is_some() {
                        tracing::info!(sensor = %id, "UTC offset changed; updating the sensor");
                    }
                    self.update_timezone(&id).await;
                }
            }
        }
    }

    /// Send this host's UTC offset. It is recorded only once accepted, so a
    /// failure is retried on the next reading.
    async fn update_timezone(&mut self, id: &str) {
        let offset = local_offset_minutes();
        if self.send(id, Command::Timezone(offset)).await {
            self.zones.insert(id.to_string(), offset);
        }
    }

    async fn send(&self, id: &str, cmd: Command) -> bool {
        match self.controls.send(id, cmd).await {
            Ok(()) => {
                tracing::info!(sensor = %id, ?cmd, "command applied");
                true
            }
            Err(e) => {
                tracing::warn!(sensor = %id, ?cmd, error = %e, "command failed");
                false
            }
        }
    }
}

fn announce(client: &AsyncClient, prefix: &str, id: &str) {
    let (topic, payload) = discovery(prefix, id);
    if let Err(e) = client.try_publish(topic, QoS::AtLeastOnce, true, payload.to_string()) {
        tracing::debug!(error = %e, "MQTT discovery not queued");
    }
}

fn publish_state(client: &AsyncClient, id: &str, reading: &Reading) {
    let Ok(payload) = serde_json::to_vec(reading) else {
        return;
    };
    if let Err(e) = client.try_publish(state_topic(id), QoS::AtMostOnce, true, payload) {
        tracing::debug!(error = %e, "MQTT state not queued");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_broker_urls() {
        assert_eq!(
            parse_url("mqtt://ha.local").unwrap(),
            Broker {
                host: "ha.local".into(),
                port: 1883,
                login: None
            }
        );
        let b = parse_url("mqtt://user%40home:p%3Ass@10.0.0.5").unwrap();
        assert_eq!(b.port, 1883);
        assert_eq!(b.login, Some(("user@home".into(), "p:ss".into())));
        let err = parse_url("mqtts://10.0.0.5").unwrap_err().to_string();
        assert!(err.contains("not supported yet"), "{err}");
        assert_eq!(parse_url("mqtt://h:1999").unwrap().port, 1999);
        assert!(parse_url("http://h").is_err());
        assert!(parse_url("not a url").is_err());
    }

    #[test]
    fn discovery_describes_one_device_per_sensor() {
        let (topic, p) = discovery("homeassistant", "02AABBCCDDEE");
        assert_eq!(topic, "homeassistant/device/upaq_02aabbccddee/config");
        assert_eq!(p["device"]["identifiers"][0], "upaq_02aabbccddee");
        assert_eq!(p["device"]["connections"][0][1], "02:aa:bb:cc:dd:ee");
        assert_eq!(p["device"]["name"], "UP-AirQuality CCDDEE");
        assert_eq!(p["state_topic"], "up-airquality/02aabbccddee/state");
        assert_eq!(p["availability"][0]["topic"], "up-airquality/status");
        assert!(p["origin"]["name"].is_string());

        let c = p["components"].as_object().unwrap();
        assert_eq!(c.len(), 19);
        let co2 = &c["co2"];
        assert_eq!(co2["platform"], "sensor");
        assert_eq!(co2["device_class"], "carbon_dioxide");
        assert_eq!(co2["unit_of_measurement"], "ppm");
        assert_eq!(co2["state_class"], "measurement");
        assert_eq!(co2["value_template"], "{{ value_json.co2 }}");
        assert_eq!(co2["unique_id"], "upaq_02aabbccddee_co2");
        // Greek mu, as Home Assistant expects.
        assert_eq!(c["pm2p5"]["unit_of_measurement"], "\u{3bc}g/m\u{b3}");
        assert!(c["voc"].get("device_class").is_none());

        let ids: std::collections::BTreeSet<_> =
            c.values().map(|v| v["unique_id"].to_string()).collect();
        assert_eq!(ids.len(), 19, "unique_ids must be unique");
    }

    #[test]
    fn discovery_includes_controls() {
        let (_, p) = discovery("homeassistant", "02AABBCCDDEE");
        let c = &p["components"];
        let b = &c["ring_brightness"];
        assert_eq!(b["platform"], "number");
        assert_eq!(
            b["state_topic"],
            "up-airquality/02aabbccddee/ring_brightness"
        );
        assert_eq!(
            b["command_topic"],
            "up-airquality/02aabbccddee/ring_brightness/set"
        );
        assert_eq!(b["max"], 100);
        assert_eq!(c["ring_metric"]["options"], json!(["CO2", "AQI"]));
        assert_eq!(
            c["locate"]["command_topic"],
            "up-airquality/02aabbccddee/locate/set"
        );
        let n = &c["night_mode"];
        assert_eq!(n["platform"], "switch");
        assert_eq!(n["state_topic"], "up-airquality/02aabbccddee/night_mode");
        assert_eq!(
            n["command_topic"],
            "up-airquality/02aabbccddee/night_mode/set"
        );
        assert_eq!(c["night_start"]["platform"], "text");
        assert_eq!(c["night_start"]["pattern"], TIME_PATTERN);
        assert_eq!(c["night_end"]["value_template"], "{{ value_json.end }}");
        assert_eq!(c["night_brightness"]["platform"], "number");
        for key in [
            "ring_brightness",
            "ring_metric",
            "locate",
            "night_mode",
            "night_start",
            "night_end",
            "night_brightness",
        ] {
            assert_eq!(c[key]["entity_category"], "config", "{key}");
            assert_eq!(c[key]["availability_mode"], "all", "{key}");
            assert_eq!(
                c[key]["availability"][1]["topic"], "up-airquality/02aabbccddee/connection",
                "{key}"
            );
        }
        // Readings keep the device-level availability (bridge status only).
        assert!(c["co2"].get("availability").is_none());
    }

    #[test]
    fn parses_own_topics() {
        assert_eq!(
            parse_topic("up-airquality/02aabbccddee/ring_brightness/set"),
            Some(("02aabbccddee", "ring_brightness", true))
        );
        assert_eq!(
            parse_topic("up-airquality/02aabbccddee/ring_metric"),
            Some(("02aabbccddee", "ring_metric", false))
        );
        for other in [
            "up-airquality/status",
            "up-airquality/a/b/get",
            "up-airquality/a/b/set/x",
            "homeassistant/status",
            "up-airqualityx/a/b",
        ] {
            assert_eq!(parse_topic(other), None, "{other}");
        }
    }

    #[test]
    fn turns_messages_into_work() {
        let ids = BTreeMap::from([("1c0b8b232f6d".to_string(), "1C0B8B232F6D".to_string())]);
        let t = |leaf: &str| format!("up-airquality/1c0b8b232f6d/{leaf}");
        let change = |change| {
            Some(Work::Change {
                id: "1C0B8B232F6D".to_string(),
                change,
            })
        };

        // Commands for a known sensor; not retained, invalid or unknown ones.
        let set = t("ring_brightness/set");
        assert_eq!(
            on_publish(&ids, &set, b"40", false),
            change(Change::RingBrightness(40))
        );
        assert_eq!(on_publish(&ids, &set, b"40", true), None);
        assert_eq!(on_publish(&ids, &set, b"400", false), None);
        let other = "up-airquality/aabbccddeeff/locate/set";
        assert_eq!(on_publish(&ids, other, b"PRESS", false), None);
        for (leaf, payload, expected) in [
            ("night_mode/set", "ON", Change::NightEnabled(true)),
            (
                "night_start/set",
                "23:15",
                Change::NightStart(DayTime::new(23, 15).unwrap()),
            ),
            (
                "night_end/set",
                "07:00",
                Change::NightEnd(DayTime::new(7, 0).unwrap()),
            ),
            ("night_brightness/set", "0", Change::NightBrightness(0)),
            ("locate/set", "PRESS", Change::Locate),
        ] {
            assert_eq!(
                on_publish(&ids, &t(leaf), payload.as_bytes(), false),
                change(expected)
            );
        }
        for (leaf, bad) in [
            ("night_start/set", "25:00"),
            ("night_mode/set", "on"),
            ("night_brightness/set", "101"),
            // Clearing a retained locate topic must not blink the LED.
            ("locate/set", ""),
        ] {
            assert_eq!(
                on_publish(&ids, &t(leaf), bad.as_bytes(), false),
                None,
                "{leaf}"
            );
        }

        // Stored settings arrive retained; our own updates echo back without
        // the flag and are ignored.
        let n = NightMode::default().to_json().to_string();
        assert_eq!(
            on_publish(&ids, &t("night_mode"), n.as_bytes(), true),
            Some(Work::Saved {
                slug: "1c0b8b232f6d".to_string(),
                id: Some("1C0B8B232F6D".to_string()),
                setting: Command::NightMode(NightMode::default()),
            })
        );
        assert_eq!(
            on_publish(&ids, &t("night_mode"), n.as_bytes(), false),
            None
        );
        assert_eq!(
            on_publish(&BTreeMap::new(), &t("ring_metric"), b"AQI", true),
            Some(Work::Saved {
                slug: "1c0b8b232f6d".to_string(),
                id: None,
                setting: Command::RingMetric(RingMetric::Aqi),
            })
        );
    }

    #[test]
    fn changes_build_on_accepted_settings() {
        let mut s = Settings::default();
        let night = |cmd| match cmd {
            Command::NightMode(n) => n,
            other => panic!("{other:?}"),
        };

        // Unset fields start from the defaults.
        let start = s.command_for(Change::NightStart(DayTime::new(23, 15).unwrap()));
        assert_eq!(night(start).start, DayTime::new(23, 15).unwrap());
        assert_eq!(night(start).end, NightMode::default().end);
        assert!(!night(start).enabled);

        // Once accepted, the next change builds on it.
        s.record(start);
        let end = night(s.command_for(Change::NightEnd(DayTime::new(7, 0).unwrap())));
        assert_eq!(end.start, DayTime::new(23, 15).unwrap());
        assert_eq!(end.end, DayTime::new(7, 0).unwrap());

        // A change the sensor did not accept is not built on.
        let _failed = s.command_for(Change::NightEnabled(true));
        assert!(!night(s.command_for(Change::NightBrightness(5))).enabled);

        // A stored setting fills a gap but never replaces a known one.
        let stored = NightMode {
            enabled: true,
            ..NightMode::default()
        };
        assert!(!s.restore(Command::NightMode(stored)));
        assert_eq!(s.night, Some(night(start)));
        assert!(s.restore(Command::RingBrightness(30)));
        assert!(!s.restore(Command::RingBrightness(80)));
        assert_eq!(s.brightness, Some(30));
        assert!(!s.restore(Command::Locate));
    }

    #[test]
    fn settings_reapply_what_was_set() {
        assert!(Settings::default().commands().is_empty());
        let s = Settings {
            brightness: Some(30),
            metric: Some(RingMetric::Aqi),
            night: Some(NightMode::default()),
        };
        assert_eq!(
            s.commands(),
            vec![
                Command::RingBrightness(30),
                Command::RingMetric(RingMetric::Aqi),
                Command::NightMode(NightMode::default()),
            ]
        );
        let (leaf, value) = setting_state(Command::NightMode(NightMode::default())).unwrap();
        assert_eq!(leaf, "night_mode");
        assert_eq!(
            serde_json::from_str::<Value>(&value).unwrap(),
            NightMode::default().to_json()
        );
        assert_eq!(setting_state(Command::Timezone(-300)), None);
        assert_eq!(
            setting_state(Command::RingBrightness(30)),
            Some(("ring_brightness", "30".to_string()))
        );
        assert_eq!(setting_state(Command::Locate), None);
    }

    #[test]
    fn discovery_for_address_ids() {
        let (topic, p) = discovery("ha", "10.0.0.7");
        assert_eq!(topic, "ha/device/upaq_10_0_0_7/config");
        assert!(p["device"].get("connections").is_none());
        assert_eq!(p["state_topic"], "up-airquality/10_0_0_7/state");
    }
}
