//! The hub's JSON API, typed on both ends: the server (core share/server.rs, share/hub) builds these, the page (web/)
//! reads them. `#[serde(default)]` everywhere, so a page and a server a version apart still understand each other.
//! GET /api/me (Me), /api/phones (PhoneList) and /api/hub/state (HubState) are documented in docs/JSON.md.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The `schema` field of a documented JSON output (docs/JSON.md): writes N, the layout version of its type. Reading
/// takes any number, so a reader of an older or newer file still gets the rest.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Schema<const N: u32>;

impl<const N: u32> Serialize for Schema<N> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u32(N)
    }
}

impl<'de, const N: u32> Deserialize<'de> for Schema<N> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        u32::deserialize(d).map(|_| Schema)
    }
}

#[cfg(feature = "schema")]
impl<const N: u32> schemars::JsonSchema for Schema<N> {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("Schema{N}").into()
    }
    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "integer", "const": N, "description": "the layout version of this JSON"})
    }
}


/// GET /api/me: who the caller is (owner or a link) and what it may do
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Me {
    pub schema: Schema<1>,
    /// what this link may do: control or view
    pub role: String,
    pub phone: Option<String>,
    pub expires: Option<u64>,
    pub local: bool,
    pub owner: bool,
    /// the server: started (unix seconds), version
    pub server: Value,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Pair {
    pub id: String,
    pub peer: Option<String>,
    pub peer_name: String,
    pub role: String,
    pub active: bool,
    pub together: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Gpu {
    pub name: String,
    pub short: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Fetch {
    pub build: String,
    pub phase: String,
    pub pct: Option<f64>,
    pub done_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
    pub speed: Option<u64>,
    pub eta_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Phone {
    pub id: String,
    pub name: String,
    pub model: String,
    pub os: String,
    pub platform: String,
    pub installed: bool,
    pub state: String,
    pub home: bool,
    pub memory_mb: Option<f64>,
    pub cpu_pct: Option<f64>,
    pub uptime_ms: Option<u64>,
    pub gpu: Option<Gpu>,
    pub screen: Vec<f64>,
    pub corner: Option<f64>,
    pub two_screens: bool,
    pub inner_active: bool,
    pub orientation: Option<String>,
    pub hinge: Option<f64>,
    pub ipad: bool,
    pub pairable: bool,
    pub pt: Vec<f64>,
    pub pair: Option<Pair>,
    pub pairs: Vec<Pair>,
    pub pair_pending: bool,
    pub default: bool,
    pub build: String,
    pub created: u64,
    pub needs_restart: bool,
    pub fetch: Option<Fetch>,
    /// who holds it (core queue.rs): an agent's session, the hub, a pool
    pub hold: Option<Hold>,
}

/// A device's holder
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Hold {
    pub holder: String,
    /// held | parked (a boot that waits may have its room) | kept (never)
    pub state: String,
}

/// GET /api/phones: the devices this link may see
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct PhoneList {
    pub schema: Schema<1>,
    pub phones: Vec<Phone>,
}

impl Phone {
    pub fn kind(&self) -> &'static str {
        match self.platform.as_str() {
            "tvos" => "tv",
            "watchos" => "watch",
            "xros" => "vision",
            _ if self.ipad => "ipad",
            _ => "iphone",
        }
    }
    pub fn live(&self) -> bool {
        self.state == "running" || self.state == "starting"
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct HubSettings {
    pub thumbnails: bool,
    pub open_on_start: bool,
    pub card_w: f64,
    pub sort: String,
    pub check_updates: bool,
    pub channel: String,
    pub appearance: String,
    pub aot_auto: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Release {
    pub tag: String,
    pub url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Update {
    pub supported: bool,
    pub version: String,
    pub check: bool,
    pub channel: String,
    pub phase: String,
    pub release: Option<Release>,
    pub progress: Option<f64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct Message {
    pub n: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct AotBrief {
    pub building: bool,
    pub progress: Option<Value>,
}

/// GET /api/hub/state: the hub's state for the page: running devices, messages, the AOT build, updates, setup
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct HubState {
    pub schema: Schema<1>,
    pub running: usize,
    pub memory_mb: f64,
    pub n: u64,
    pub messages: Vec<Message>,
    pub aot: AotBrief,
    pub update: Update,
    pub setup_needed: bool,
    pub hub: HubSettings,
    pub local: bool,
    /// the Apple Account may be used here: the local browser, or the owner on their tailnet
    #[serde(default)]
    pub account: bool,
    pub pools: bool,
}
