//! Settings, read from a JSON file. Every field is optional.

use std::{
    collections::{HashMap, HashSet},
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
};

use azalea::BlockPos;
use azalea_attach::{AttachPlugin, ClientAuth, RefreshMode, RefreshSettings};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    autolog::AutoDisconnect,
    chat::ChatConfig,
    guest::{ActionLimiter, ChatHistory, CoordObfConfig, Spectators},
    idle::{AntiAfk, AutoKill, AutoLook, TotemOptions},
    life::{AutoReconnect, AutoRespawn},
    supplies::SuppliesConfig,
    visual::VisualRange,
    watch::{SessionLimit, Task},
    webhook::{Notify, WebhookConfig},
};

/// A sub-block position for `home`: feet coordinates in the world.
///
/// Serializes as `[x, y, z]` floats. When deserializing, three integers
/// (`[10, 64, -3]`) are treated as legacy block coordinates and placed at that
/// block's bottom center `(10.5, 64.0, -2.5)`. If any coordinate is a float
/// (`[10.0, 64.0, -3.0]` or `[10.85, 64.5, -2.2]`), the exact values are kept.
#[derive(Clone, Copy, Debug)]
pub struct HomePos(pub azalea::Vec3);

impl HomePos {
    pub fn new(x: f64, y: f64, z: f64) -> Self {
        let norm = |v: f64| if v == 0.0 { 0.0 } else { v };
        Self(azalea::Vec3::new(norm(x), norm(y), norm(z)))
    }

    pub fn from_vec3(v: azalea::Vec3) -> Self {
        Self::new(v.x, v.y, v.z)
    }

    pub fn from_block(p: BlockPos) -> Self {
        Self::new(
            f64::from(p.x) + 0.5,
            f64::from(p.y),
            f64::from(p.z) + 0.5,
        )
    }

    pub fn vec3(self) -> azalea::Vec3 {
        self.0
    }

    pub fn block_pos(self) -> BlockPos {
        BlockPos::from(self.0)
    }

    pub fn x(self) -> f64 {
        self.0.x
    }

    pub fn y(self) -> f64 {
        self.0.y
    }

    pub fn z(self) -> f64 {
        self.0.z
    }

    pub fn is_valid(self) -> bool {
        self.0.x.is_finite()
            && self.0.y.is_finite()
            && self.0.z.is_finite()
            && self.0.x.abs() <= 30_000_000.0
            && self.0.z.abs() <= 30_000_000.0
            && self.0.y.abs() <= 10_000.0
    }
}

impl PartialEq for HomePos {
    fn eq(&self, other: &Self) -> bool {
        (self.0.x.to_bits(), self.0.y.to_bits(), self.0.z.to_bits())
            == (
                other.0.x.to_bits(),
                other.0.y.to_bits(),
                other.0.z.to_bits(),
            )
    }
}

impl Eq for HomePos {}

impl std::hash::Hash for HomePos {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.x.to_bits().hash(state);
        self.0.y.to_bits().hash(state);
        self.0.z.to_bits().hash(state);
    }
}

impl std::fmt::Display for HomePos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.2} {:.2} {:.2}", self.0.x, self.0.y, self.0.z)
    }
}

impl Serialize for HomePos {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(3))?;
        seq.serialize_element(&self.0.x)?;
        seq.serialize_element(&self.0.y)?;
        seq.serialize_element(&self.0.z)?;
        seq.end()
    }
}

impl<'de> Deserialize<'de> for HomePos {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        enum Coord {
            Int(i64),
            Float(f64),
        }

        impl Coord {
            fn to_f64(&self) -> f64 {
                match *self {
                    Coord::Int(v) => v as f64,
                    Coord::Float(v) => v,
                }
            }
        }

        struct CoordVisitor;

        impl<'de> serde::de::Visitor<'de> for CoordVisitor {
            type Value = Coord;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a finite number")
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                Ok(Coord::Int(v))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                if let Ok(i) = i64::try_from(v) {
                    Ok(Coord::Int(i))
                } else {
                    let f = v as f64;
                    if f.is_finite() {
                        Ok(Coord::Float(f))
                    } else {
                        Err(E::custom("coordinate must be finite"))
                    }
                }
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                if v.is_finite() {
                    Ok(Coord::Float(v))
                } else {
                    Err(E::custom("coordinate must be finite"))
                }
            }
        }

        impl<'de> Deserialize<'de> for Coord {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                deserializer.deserialize_any(CoordVisitor)
            }
        }

        struct HomePosVisitor;

        impl<'de> serde::de::Visitor<'de> for HomePosVisitor {
            type Value = HomePos;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("[x, y, z] coordinates")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let x: Coord = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                let y: Coord = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                let z: Coord = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(2, &self))?;
                if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(serde::de::Error::invalid_length(4, &self));
                }
                Ok(match (x, y, z) {
                    (Coord::Int(x), Coord::Int(y), Coord::Int(z)) => {
                        HomePos::new(x as f64 + 0.5, y as f64, z as f64 + 0.5)
                    }
                    (x, y, z) => HomePos::new(x.to_f64(), y.to_f64(), z.to_f64()),
                })
            }
        }

        deserializer.deserialize_seq(HomePosVisitor)
    }
}

// no Debug: it would print API passwords
#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: String,
    /// The account name (offline) or the Microsoft account's email
    /// (`"auth": "microsoft"`). Never written out: it is a secret.
    #[serde(skip_serializing)]
    pub account: String,
    /// `offline` (default) or `microsoft`.
    pub auth: AuthMode,
    /// Where Microsoft login tokens are cached (`--login` writes it).
    pub auth_cache: PathBuf,
    /// Where the bot waits. Defaults to where it first spawns.
    pub home: Option<HomePos>,
    /// Print block coordinates in the log (off: they are left out).
    pub log_coords: bool,
    /// How close the bot gets to a trapdoor before clicking it.
    pub reach: f64,
    /// Players allowed to use the bot. Empty lets everyone pull their own
    /// chambers.
    pub whitelist: HashSet<Uuid>,
    /// Server ticks to wait for the pearl to go once the trapdoor flipped.
    pub verify_ticks: u64,
    /// Clicks per pull, 1 to 4. A retry only happens once the server has
    /// answered the last click and the trapdoor still hasn't moved.
    pub max_clicks: u32,
    pub cooldown_s: u64,
    pub queue_cap: usize,
    pub chambers_file: PathBuf,
    pub api: ApiConfig,
    /// Attach a vanilla client to the bot (`azalea-attach`). Off unless set.
    /// Not in the settings tree (see [`crate::settings`]).
    #[serde(skip_serializing)]
    pub attach: Option<AttachConfig>,
    /// URLs to POST events to. None by default. Secret: never shown.
    #[serde(skip_serializing)]
    pub webhooks: Vec<WebhookConfig>,
    /// Pearls the bot drops to a player after pulling their pearl, so they
    /// can stash a new one. 0 drops none.
    pub drop_pearls: u32,
    /// Pearls and food: a barrel to restock from, and when to eat.
    pub supplies: SuppliesConfig,
    /// Chambers one player may have. 0 is no limit.
    pub pearl_limit: usize,
    /// `load <base_name>` pulls the sender's nearest chamber here. Empty:
    /// none. The admin's `/pp base` or `POST /base_name` overrides it.
    pub base_name: String,
    /// Swing the arm now and then while idle, so the server doesn't kick
    /// the bot for being AFK.
    pub anti_afk: AntiAfk,
    /// Look at the nearest player while idle.
    pub auto_look: AutoLook,
    /// Keep a totem of undying in the offhand.
    pub auto_totem: bool,
    /// When auto-totem holds a totem, and what it tells of pops.
    pub totem: TotemOptions,
    /// Put on the best armour the bot carries (it never goes to a barrel
    /// for it).
    pub auto_armor: bool,
    /// What the bot does after dying.
    pub auto_respawn: AutoRespawn,
    /// The wait before a rejoin, and how many tries.
    pub auto_reconnect: AutoReconnect,
    /// Which events ping a webhook's `mention`.
    pub notify: Notify,
    /// Attack hostile mobs in reach while idle.
    pub auto_kill: AutoKill,
    /// Alerts when a player comes into or leaves the bot's view.
    pub visual_range: VisualRange,
    /// Leave the server when something dangerous happens.
    pub auto_disconnect: AutoDisconnect,
    /// Players the bot never alerts about or leaves for: names or UUIDs.
    pub friends: Vec<String>,
    /// Players whose commands are ignored and who are never alerted about
    /// (`visual_range.ignore` is the same list, kept for old configs).
    pub ignore: Vec<String>,
    /// Players whose joining or leaving the server is told (the webhook
    /// event `stalk`).
    pub stalk: Vec<String>,
    /// Queue positions to warn at (the webhook event `queue_warning`).
    pub queue_warning: Vec<u32>,
    /// The server's session time limit, for warnings before it.
    pub session_limit: SessionLimit,
    /// Commands run after a delay, every so often or on an event.
    #[serde(skip_serializing)]
    pub tasks: Vec<Task>,
    /// Command words, public chat commands, anti-spam.
    pub chat: ChatConfig,
    /// Who may watch the bot through the attach (see [`crate::guest`]).
    pub spectators: Spectators,
    /// What a pilot who isn't an owner may do. Owners are never limited.
    pub action_limiter: ActionLimiter,
    /// Chat sent to a client that joins.
    pub chat_history: ChatHistory,
    /// Experimental: shift the coordinates a client sees.
    pub coord_obf: CoordObfConfig,
    /// The view distance the bot asks the server for, in chunks (2 to 32).
    /// Small by default: the bot only needs the chunks around its chambers,
    /// and every chunk it is sent costs memory and CPU.
    pub view_distance: u8,
    /// Things worth telling the admin at startup (old keys that were
    /// mapped). Not a setting.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl Config {
    /// Whether players in view are tracked: alerts or autolog want them.
    pub fn tracks_players(&self) -> bool {
        self.visual_range.enabled || self.auto_disconnect.watches_players()
    }

    /// Whether totem pops are watched: autolog or pop alerts want them.
    pub fn watches_pops(&self) -> bool {
        self.auto_disconnect.watches_pops() || self.totem.watches_pops()
    }

    /// Whether the queue's texts are still wanted once the bot is in the
    /// game: what acts on a queue position or the tab list over time.
    pub fn reads_queue_in_game(&self) -> bool {
        !self.queue_warning.is_empty()
            || !self.stalk.is_empty()
            || !self.tasks.is_empty()
            || self.session_limit.minutes > 0
    }

    /// Whether the server's queue texts (tab list header, action bar) are
    /// read: something shows them, or alerts and the autolog must not fire
    /// while the bot waits in the queue.
    pub fn reads_queue(&self) -> bool {
        self.attach.is_some()
            || self.api.enabled
            || self.visual_range.enabled
            || self.auto_disconnect.enabled
            || self.reads_queue_in_game()
    }
}

/// A serde error without the value that was wrong: a token pasted into the
/// wrong field must not come back in a log or a reply. The key and the
/// expected type stay.
pub fn scrub(error: &str) -> String {
    let mut out = error.to_owned();
    for (start, said) in [
        ("invalid type: ", "wrong type"),
        ("invalid value: ", "invalid value"),
    ] {
        if let Some(i) = out.find(start)
            && let Some(j) = out[i..].rfind(", expected ")
        {
            out.replace_range(i..i + j, said);
        }
    }
    // `unknown variant `x`, expected one of ...`
    if let Some(i) = out.find("unknown variant `")
        && let Some(j) = out[i..].rfind("`, expected ")
    {
        out.replace_range(i..i + j + 1, "unknown value");
    }
    out
}

static LOG_COORDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn set_log_coords(on: bool) {
    LOG_COORDS.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn log_coords() -> bool {
    LOG_COORDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// ` at <pos>` for a log line if `log_coords` is on, else nothing.
pub fn at(pos: impl std::fmt::Display) -> String {
    if log_coords() {
        format!(" at {pos}")
    } else {
        String::new()
    }
}

/// The config the bot runs now. Settings commands swap it whole, so a
/// reader keeps the one it took. Take it with [`Live::get`] and drop it:
/// don't keep it across an await.
#[derive(Clone, Default)]
pub struct Live(Arc<parking_lot::RwLock<Arc<Config>>>);

impl Live {
    pub fn new(config: Config) -> Self {
        set_log_coords(config.log_coords);
        Self(Arc::new(parking_lot::RwLock::new(Arc::new(config))))
    }

    pub fn get(&self) -> Arc<Config> {
        self.0.read().clone()
    }

    pub fn set(&self, config: Arc<Config>) {
        set_log_coords(config.log_coords);
        *self.0.write() = config;
    }
}

/// Where a vanilla 1.21.4 client can attach to the bot and take it over.
/// Pulls pause while a client has control.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachConfig {
    /// Loopback or private unless `allow_public_bind`.
    pub bind: SocketAddr,
    /// `online` (Mojang's session server) or `offline` (loopback only).
    #[serde(default)]
    pub client_auth: ClientAuth,
    /// Who may attach. Everyone listed gets full control of the bot's
    /// account. Empty lets nobody in.
    #[serde(default)]
    pub allow: Vec<Uuid>,
    /// Who may only watch (the pilots may too). `/pp spectator whitelist`
    /// changes it while the bot runs.
    #[serde(default)]
    pub spectator_allow: Vec<Uuid>,
    /// Spectators at once (1 to 16). Read at startup.
    #[serde(default = "default_max_spectators")]
    pub max_spectators: usize,
    #[serde(default)]
    pub allow_public_bind: bool,
    /// Command names the attached player may type without `/pp`: `/status`
    /// goes to the bot, not the server. Leave out names a server has (home,
    /// help, tp, msg, ...).
    #[serde(default = "default_commands")]
    pub commands: Vec<String>,
    /// A chat message that starts with this goes to the bot (`!status`),
    /// never to the server. Empty turns it off.
    #[serde(default = "default_chat_prefix")]
    pub chat_prefix: String,
    /// `on` (the server sees two view distance changes) or `off`.
    #[serde(default)]
    pub refresh: RefreshMode,
    /// What a client's server list shows for the listener.
    #[serde(default)]
    pub server_list: crate::server_list::ServerListConfig,
}

pub const DEFAULT_MAX_SPECTATORS: usize = 4;

fn default_max_spectators() -> usize {
    DEFAULT_MAX_SPECTATORS
}

fn default_commands() -> Vec<String> {
    [
        "status",
        "chambers",
        "pulls",
        "esp",
        "killaura",
        "autoeat",
        "autototem",
        "settings",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn default_chat_prefix() -> String {
    "!".to_owned()
}

/// The default `commands` and `chat_prefix`.
pub fn attach_defaults() -> (Vec<String>, String) {
    (default_commands(), default_chat_prefix())
}

/// Commands that hold secrets (a webhook URL, a password): always the
/// bot's, never sent to the server, whatever `attach.commands` lists.
pub const ALWAYS_APP_COMMANDS: [&str; 6] =
    ["webhook", "webhooks", "hook", "apiuser", "owner", "owners"];

impl AttachConfig {
    /// The names the attached player's `/<name>` goes to the bot for:
    /// `commands` and [`ALWAYS_APP_COMMANDS`].
    pub fn app_commands(&self) -> Vec<String> {
        let mut out = self.commands.clone();
        for name in ALWAYS_APP_COMMANDS {
            if !out.iter().any(|c| c.eq_ignore_ascii_case(name)) {
                out.push(name.to_owned());
            }
        }
        out
    }

    /// The command names and chat prefix are checked here.
    pub fn check_commands(&self) -> Result<(), String> {
        for name in &self.commands {
            if !crate::pilot::is_command(name) {
                return Err("attach.commands: an entry is not a bot command".to_owned());
            }
        }
        let p = &self.chat_prefix;
        if p.chars().count() > 3 || p.chars().any(|c| c.is_whitespace() || c == '/' || c == '§') {
            return Err("attach.chat_prefix is up to 3 characters, no space or /".to_owned());
        }
        Ok(())
    }

    pub fn plugin(&self) -> AttachPlugin {
        let refresh = match self.refresh {
            RefreshMode::On => RefreshSettings::default(),
            RefreshMode::Off => RefreshSettings::off(),
        };
        AttachPlugin::new(self.bind)
            .client_auth(self.client_auth)
            .allow(self.allow.iter().copied())
            .spectator_allow(self.spectator_allow.iter().copied())
            .max_spectators(self.max_spectators)
            .allow_public_bind(self.allow_public_bind)
            .refresh(refresh)
    }
}

/// How the bot logs in.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    #[default]
    Offline,
    Microsoft,
}

/// The optional HTTP API. Off, and only on localhost, by default.
#[derive(Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiConfig {
    pub enabled: bool,
    pub bind: String,
    /// Player UUID -> API password.
    #[serde(skip_serializing)]
    pub users: HashMap<Uuid, String>,
    /// Password of the `admin` login (management TUI).
    #[serde(skip_serializing)]
    pub admin_password: String,
    /// A second listener for the `peer` login only (a hub acting for
    /// players, labels and states only). Must be a Tailscale address
    /// (100.64.0.0/10 or fd7a:115c:a1e0::/48). Empty turns it off.
    pub peer_bind: String,
    /// Password of the `peer` login. Needed with `peer_bind`.
    #[serde(skip_serializing)]
    pub peer_password: String,
    /// Let `bind` be an address other than loopback or Tailscale. Basic
    /// auth is plaintext: only behind a TLS proxy.
    pub allow_public_bind: bool,
}

/// Whether `ip` is in Tailscale's address ranges.
pub fn tailscale_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (64..128).contains(&b)
        }
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "127.0.0.1:8095".to_owned(),
            users: HashMap::new(),
            admin_password: String::new(),
            peer_bind: String::new(),
            peer_password: String::new(),
            allow_public_bind: false,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: "localhost".to_owned(),
            account: "pearl_puller".to_owned(),
            auth: AuthMode::Offline,
            auth_cache: "azalea-auth.json".into(),
            home: None,
            log_coords: false,
            reach: 4.5,
            whitelist: HashSet::new(),
            verify_ticks: 40,
            max_clicks: 4,
            cooldown_s: 30,
            queue_cap: 8,
            chambers_file: "chambers.json".into(),
            api: ApiConfig::default(),
            attach: None,
            webhooks: Vec::new(),
            drop_pearls: 1,
            supplies: SuppliesConfig::default(),
            pearl_limit: 10,
            base_name: String::new(),
            anti_afk: AntiAfk::default(),
            auto_look: AutoLook::default(),
            auto_totem: true,
            totem: TotemOptions::default(),
            auto_armor: false,
            auto_respawn: AutoRespawn::default(),
            auto_reconnect: AutoReconnect::default(),
            notify: Notify::default(),
            auto_kill: AutoKill::default(),
            chat: ChatConfig::default(),
            spectators: Spectators::default(),
            action_limiter: ActionLimiter::default(),
            chat_history: ChatHistory::default(),
            coord_obf: CoordObfConfig::default(),
            visual_range: VisualRange::default(),
            auto_disconnect: AutoDisconnect::default(),
            friends: Vec::new(),
            ignore: Vec::new(),
            stalk: Vec::new(),
            queue_warning: Vec::new(),
            session_limit: SessionLimit::default(),
            tasks: Vec::new(),
            view_distance: 4,
            warnings: Vec::new(),
        }
    }
}

/// The longest `queue_cap`.
const MAX_QUEUE: usize = 256;
/// The longest cooldown or interval, in seconds.
const MAX_SECONDS: u64 = 86_400;

/// Keys that older versions read: still accepted, mapped to where the
/// setting lives now, with a warning. Returns the warnings.
fn migrate_old_keys(root: &mut serde_json::Value) -> Vec<String> {
    use serde_json::{Map, Value};
    fn sub<'a>(map: &'a mut Map<String, Value>, key: &str) -> Option<&'a mut Map<String, Value>> {
        map.entry(key)
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
    }
    let mut warnings = Vec::new();
    let Some(root) = root.as_object_mut() else {
        return warnings;
    };
    if let Some(on) = root.remove("public_chat") {
        warnings.push("\"public_chat\" is now \"chat.public_commands\"".to_owned());
        if let Some(chat) = sub(root, "chat") {
            chat.entry("public_commands").or_insert(on);
        }
    }
    if let Some(text) = root.remove("saved_message") {
        warnings.push("\"saved_message\" is now \"chat.messages.saved\"".to_owned());
        let messages = sub(root, "chat").and_then(|c| sub(c, "messages"));
        if let Some(messages) = messages {
            messages.entry("saved").or_insert(text);
        }
    }
    // a reason no pull ever ends with any more: dropped, not an error
    let reasons = root
        .get_mut("chat")
        .and_then(|c| c.get_mut("messages"))
        .and_then(|m| m.get_mut("reasons"))
        .and_then(Value::as_object_mut);
    if reasons.is_some_and(|r| r.remove("combat").is_some()) {
        warnings.push("\"chat.messages.reasons.combat\" is no longer used".to_owned());
    }
    if let Some(chat) = root.get_mut("chat").and_then(Value::as_object_mut)
        && let Some(on) = chat.remove("reply_public")
    {
        warnings.push("\"chat.reply_public\" is no longer used: replies go by whisper".to_owned());
        if on == Value::Bool(true) {
            chat.entry("reply_to")
                .or_insert(Value::String("public".to_owned()));
        }
    }
    warnings
}

impl Config {
    /// The config in `path` and its parsed JSON object (defaults/`{}` without
    /// a path), read once from disk. Errors name the file.
    pub fn load_with_value(path: Option<&str>) -> eyre::Result<(Self, serde_json::Value)> {
        let Some(path) = path else {
            return Ok((Self::default(), serde_json::json!({})));
        };
        let json = fs::read_to_string(path).map_err(|e| eyre::eyre!("can't read {path}: {e}"))?;
        let value = serde_json::from_str(&json).map_err(|e| eyre::eyre!("{path}: {e}"))?;
        let cfg = Self::parse(&json).map_err(|e| eyre::eyre!("{path}: {e}"))?;
        Ok((cfg, value))
    }

    /// The config in `path`, or the defaults without one. Errors name the
    /// file.
    #[cfg(test)]
    pub fn load(path: Option<&str>) -> eyre::Result<Self> {
        Self::load_with_value(path).map(|(cfg, _)| cfg)
    }

    pub fn parse(json: &str) -> eyre::Result<Self> {
        Self::parse_with(json, true)
    }

    /// `parse` of a value, without reading the server list icon file (a
    /// settings check must not depend on the disk). Its errors carry no
    /// position in the text: the text holds secrets.
    pub fn parse_live(mut value: serde_json::Value) -> eyre::Result<Self> {
        let warnings = migrate_old_keys(&mut value);
        let config = serde_json::from_value(value).map_err(|e| eyre::eyre!(scrub(&e.to_string())))?;
        Self::checked(config, warnings, false)
    }

    fn parse_with(json: &str, icon_file: bool) -> eyre::Result<Self> {
        let mut value: serde_json::Value = serde_json::from_str(json)?;
        let warnings = migrate_old_keys(&mut value);
        // the text parse gives the line and column of a mistake
        let config: Self = if warnings.is_empty() {
            serde_json::from_str(json)
        } else {
            serde_json::from_value(value)
        }
        .map_err(|e| eyre::eyre!(scrub(&e.to_string())))?;
        Self::checked(config, warnings, icon_file)
    }

    fn checked(mut config: Self, warnings: Vec<String>, icon_file: bool) -> eyre::Result<Self> {
        config.warnings = warnings;
        if let Some(h) = config.home
            && !h.is_valid()
        {
            eyre::bail!("home must be finite coordinates within the world");
        }
        config.auto_kill.check().map_err(|e| eyre::eyre!(e))?;
        if !config.base_name.is_empty()
            && crate::station::parse_name(&config.base_name)
                .ok()
                .flatten()
                .is_none()
        {
            eyre::bail!("base_name must be 1 to 32 letters, digits, _ or -");
        }
        let same_ci = |a: &std::path::Path, b: &std::path::Path| {
            a.to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy())
        };
        if same_ci(&config.chambers_file, std::path::Path::new("config.json"))
            || config.chambers_file.file_name().is_some_and(|n| {
                let s = n.to_string_lossy();
                s.eq_ignore_ascii_case("station.json") || s.eq_ignore_ascii_case("station")
            })
        {
            eyre::bail!(
                "chambers_file can't be station.json or config.json: other settings live there"
            );
        }
        if !(1..=4).contains(&config.max_clicks) {
            eyre::bail!("max_clicks must be 1 to 4");
        }
        if !(config.reach > 0.0 && config.reach <= 6.0) {
            eyre::bail!("reach must be over 0 and at most 6 blocks");
        }
        if !(1..=MAX_QUEUE).contains(&config.queue_cap) {
            eyre::bail!("queue_cap must be 1 to {MAX_QUEUE}");
        }
        for (key, text) in [("server", &config.server), ("account", &config.account)] {
            if text.trim().is_empty() {
                eyre::bail!("{key} can't be empty");
            }
        }
        if config.verify_ticks == 0 {
            eyre::bail!("verify_ticks must be at least 1 (20 is one second)");
        }
        if !(2..=32).contains(&config.view_distance) {
            eyre::bail!("view_distance must be 2 to 32 chunks");
        }
        config
            .anti_afk
            .check(MAX_SECONDS)
            .map_err(|e| eyre::eyre!(e))?;
        config.supplies.check().map_err(|e| eyre::eyre!(e))?;
        config.totem.check().map_err(|e| eyre::eyre!(e))?;
        config.auto_respawn.check().map_err(|e| eyre::eyre!(e))?;
        config.auto_reconnect.check().map_err(|e| eyre::eyre!(e))?;
        let look = config.auto_look.range;
        if !(look.is_finite() && look >= 0.0) {
            eyre::bail!("auto_look.range must be 0 or more blocks");
        }
        // added to clock readings: past this they would overflow them
        for (key, secs) in [
            ("cooldown_s", config.cooldown_s),
            ("supplies.restock_every_s", config.supplies.restock_every_s),
        ] {
            if secs > MAX_SECONDS {
                eyre::bail!("{key} must be at most {MAX_SECONDS} (a day)");
            }
        }
        let api = &config.api;
        if api.enabled
            && ((api.users.is_empty()
                && api.admin_password.is_empty()
                && api.peer_password.is_empty())
                || api.users.values().any(String::is_empty))
        {
            eyre::bail!("the API is enabled but has no users or an empty password");
        }
        // an empty bind is no local listener (the peer one may be all there
        // is). The address is checked whatever allow_public_bind says: a
        // typo must not wait for the listener to fail, over and over
        if api.enabled && !api.bind.is_empty() {
            let addr: std::net::SocketAddr = api
                .bind
                .parse()
                .map_err(|_| eyre::eyre!("api.bind: not an address:port"))?;
            let private = addr.ip().is_loopback() || tailscale_ip(addr.ip());
            if !private && !api.allow_public_bind {
                eyre::bail!(
                    "api.bind must be loopback or Tailscale (plaintext passwords); \
                     set api.allow_public_bind behind a TLS proxy"
                );
            }
        }
        for (key, path) in [
            ("auth_cache", &config.auth_cache),
            ("chambers_file", &config.chambers_file),
        ] {
            let plain = |p: &std::path::Path| {
                let raw = p.to_string_lossy();
                !raw.ends_with('/')
                    && !raw.ends_with(std::path::MAIN_SEPARATOR)
                    && p.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
            };
            // tests keep their files in the temp folder
            let temp = cfg!(test)
                && path.starts_with(std::env::temp_dir())
                && path
                    .components()
                    .all(|c| !matches!(c, std::path::Component::ParentDir));
            let inside = !path.as_os_str().is_empty() && (plain(path) || temp);
            if !inside {
                eyre::bail!("{key} must be a file name inside the bot's folder, without ..");
            }
        }
        // the login cache is rewritten whole: it must not be one of our files
        let same = |a: &std::path::Path, b: &std::path::Path| {
            a.to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy())
        };
        if [
            std::path::Path::new("station.json"),
            std::path::Path::new("config.json"),
            &config.chambers_file,
            &crate::station::file(&config.chambers_file),
        ]
        .iter()
        .any(|own| same(&config.auth_cache, own))
        {
            eyre::bail!("auth_cache can't be station.json, config.json or chambers_file");
        }
        if api.enabled && api.bind.is_empty() && api.peer_bind.is_empty() {
            eyre::bail!("the API is enabled but api.bind and api.peer_bind are both empty");
        }
        if api.enabled && !api.peer_password.is_empty() && api.peer_bind.is_empty() {
            eyre::bail!(
                "api.peer_password is set but api.peer_bind is empty: nothing would listen"
            );
        }
        if !api.peer_bind.is_empty() {
            let addr: std::net::SocketAddr = api
                .peer_bind
                .parse()
                .map_err(|_| eyre::eyre!("api.peer_bind: not an address:port"))?;
            if !tailscale_ip(addr.ip()) {
                eyre::bail!("api.peer_bind must be a Tailscale address (100.64.0.0/10)");
            }
            if api.peer_password.chars().count() < 16 {
                eyre::bail!("api.peer_password must be at least 16 characters");
            }
        }
        if let Some(attach) = &config.attach {
            attach
                .plugin()
                .check()
                .map_err(|e| eyre::eyre!("attach: {e}"))?;
            attach
                .server_list
                .check(icon_file)
                .map_err(|e| eyre::eyre!(e))?;
            attach.check_commands().map_err(|e| eyre::eyre!(e))?;
            if !(1..=crate::guest::MAX_SPECTATORS).contains(&attach.max_spectators) {
                eyre::bail!(
                    "attach.max_spectators must be 1 to {}",
                    crate::guest::MAX_SPECTATORS
                );
            }
            if matches!(attach.refresh, RefreshMode::On) && config.view_distance <= 2 {
                eyre::bail!("attach.refresh = \"on\" requires view_distance > 2");
            }
        }
        config.chat.check().map_err(|e| eyre::eyre!(e))?;
        config.action_limiter.check().map_err(|e| eyre::eyre!(e))?;
        config.chat_history.check().map_err(|e| eyre::eyre!(e))?;
        config.coord_obf.check().map_err(|e| eyre::eyre!(e))?;
        config
            .visual_range
            .check(MAX_SECONDS)
            .map_err(|e| eyre::eyre!(e))?;
        config
            .auto_disconnect
            .check(MAX_SECONDS)
            .map_err(|e| eyre::eyre!(e))?;
        crate::watch::check_names("friends", &config.friends).map_err(|e| eyre::eyre!(e))?;
        // one list: what visual_range.ignore holds is ignored everywhere
        let old: Vec<String> = config
            .visual_range
            .ignore
            .iter()
            .filter(|e| {
                !config
                    .ignore
                    .iter()
                    .any(|i| crate::visual::same_entry(i, e))
            })
            .cloned()
            .collect();
        config.ignore.extend(old);
        crate::watch::check_names("ignore", &config.ignore).map_err(|e| eyre::eyre!(e))?;
        crate::watch::check_names("stalk", &config.stalk).map_err(|e| eyre::eyre!(e))?;
        crate::watch::check_positions(&config.queue_warning).map_err(|e| eyre::eyre!(e))?;
        config.session_limit.check().map_err(|e| eyre::eyre!(e))?;
        crate::watch::check_tasks(&config.tasks).map_err(|e| eyre::eyre!(e))?;
        for (i, hook) in config.webhooks.iter().enumerate() {
            hook.check()
                .map_err(|e| eyre::eyre!("webhooks[{i}]: {e}"))?;
        }
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_range_is_checked() {
        let c = Config::parse(r#"{}"#).unwrap();
        assert!(!c.visual_range.enabled && c.visual_range.ignore_chamber_owners);
        assert_eq!(c.visual_range.cooldown_s, 60);
        let c = Config::parse(
            r#"{"visual_range": {"enabled": true, "leave": false, "ignore": ["Steve"]}}"#,
        )
        .unwrap();
        assert!(c.visual_range.enabled && !c.visual_range.leave && c.visual_range.enter);
        for bad in [
            r#"{"visual_range": {"ignore": ["not a name"]}}"#,
            r#"{"visual_range": {"cooldown_s": 999999}}"#,
            r#"{"visual_range": {"typo": 1}}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn auto_disconnect_is_checked() {
        use crate::autolog::Reconnect;
        let c = Config::parse(r#"{}"#).unwrap();
        let a = &c.auto_disconnect;
        assert!(!a.enabled && a.health && a.health_below == 6);
        assert_eq!((a.min_totems, a.reconnect), (1, Reconnect::After(300)));
        assert!(!a.while_attached && c.friends.is_empty());
        let c = Config::parse(
            r#"{"auto_disconnect": {"enabled": true, "reconnect": "never", "health_below": 20},
                "friends": ["Steve", "00000000-0000-0000-0000-000000000001"]}"#,
        )
        .unwrap();
        assert!(c.auto_disconnect.enabled && c.tracks_players());
        assert_eq!(c.auto_disconnect.reconnect, Reconnect::Never);
        assert_eq!(c.friends.len(), 2);
        for bad in [
            r#"{"auto_disconnect": {"health_below": 0}}"#,
            r#"{"auto_disconnect": {"health_below": 21}}"#,
            r#"{"auto_disconnect": {"min_totems": 41}}"#,
            r#"{"auto_disconnect": {"reconnect": 0}}"#,
            r#"{"auto_disconnect": {"reconnect": 999999}}"#,
            r#"{"auto_disconnect": {"reconnect": "later"}}"#,
            r#"{"auto_disconnect": {"typo": 1}}"#,
            r#"{"friends": ["not a name"]}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn partial_config_uses_defaults() {
        let c = Config::parse(
            r#"{"home": [10, 64, -3],
                "whitelist": ["00000000-0000-0000-0000-000000000001"]}"#,
        )
        .unwrap();
        assert_eq!(c.home, Some(HomePos::new(10.5, 64.0, -2.5)));
        assert!(c.whitelist.contains(&Uuid::from_u128(1)));
        assert_eq!(c.verify_ticks, 40);
        assert_eq!(c.max_clicks, 4);
        assert!(!c.api.enabled);
        assert_eq!(c.api.bind, "127.0.0.1:8095");
        assert!(Config::parse(r#"{"typo": 1}"#).is_err());
        // public commands are chat.public_commands, off by default
        assert!(!c.chat.public_commands && c.warnings.is_empty());
        let c = Config::parse(
            r#"{"chat": {"public_commands": true, "prefix": "!",
                         "anti_spam": {"enabled": true, "format": " {{}}"},
                         "commands": {"pull": ["load"]}}}"#,
        )
        .unwrap();
        assert!(c.chat.public_commands && c.chat.anti_spam.enabled);
        assert_eq!(c.chat.commands.pull, ["load"]);
        assert!(Config::parse(r#"{"chat": {"anti_spam": {"format": "x"}}}"#).is_err());
    }

    #[test]
    fn home_pos_supports_legacy_ints_and_sub_block_floats() {
        let legacy: HomePos = serde_json::from_str("[10, 64, -3]").unwrap();
        assert_eq!(legacy, HomePos::new(10.5, 64.0, -2.5));

        let sub: HomePos = serde_json::from_str("[10.85, 64.5, -2.2]").unwrap();
        assert_eq!(sub, HomePos::new(10.85, 64.5, -2.2));
        let json = serde_json::to_string(&sub).unwrap();
        assert_eq!(serde_json::from_str::<HomePos>(&json).unwrap(), sub);

        let exact_corner = HomePos::new(10.0, 64.0, -3.0);
        let corner_json = serde_json::to_string(&exact_corner).unwrap();
        assert_eq!(corner_json, "[10.0,64.0,-3.0]");
        assert_eq!(
            serde_json::from_str::<HomePos>(&corner_json).unwrap(),
            exact_corner
        );

        let mixed: HomePos = serde_json::from_str("[10.85, 64, -2.2]").unwrap();
        assert_eq!(mixed, HomePos::new(10.85, 64.0, -2.2));

        assert_eq!(HomePos::new(-0.0, 64.0, -0.0), HomePos::new(0.0, 64.0, 0.0));
        assert!(Config::parse(r#"{"home": [30000001.0, 64.0, 0.0]}"#).is_err());
        assert!(Config::parse(r#"{"home": [0.0, 10001.0, 0.0]}"#).is_err());
    }

    #[test]
    fn old_keys_are_mapped_with_a_warning() {
        let c = Config::parse(
            r#"{"public_chat": true, "saved_message": "kept",
                "chat": {"reply_public": true, "prefix": "!"}}"#,
        )
        .unwrap();
        assert!(c.chat.public_commands);
        assert_eq!(c.chat.messages.saved, "kept");
        assert_eq!(c.chat.reply_to, crate::chat::Target::Public);
        assert_eq!(c.chat.prefix, "!");
        assert_eq!(c.warnings.len(), 3);
        // a new key wins over the old one; unknown keys still fail
        let c =
            Config::parse(r#"{"public_chat": true, "chat": {"public_commands": false}}"#).unwrap();
        assert!(!c.chat.public_commands);
        assert!(Config::parse(r#"{"public_chat": true, "typo": 1}"#).is_err());
        // old message keys are still accepted in chat.messages
        let c = Config::parse(
            r#"{"chat": {"messages": {"pull_cooldown": "wait", "reply_cooldown": "x"}}}"#,
        );
        assert!(c.is_ok());
    }

    #[test]
    fn errors_name_the_file() {
        let e = Config::load(Some("/nonexistent/pp.json")).err().unwrap();
        assert!(e.to_string().contains("/nonexistent/pp.json"), "{e}");
        let path = std::env::temp_dir().join(format!("pp_cfg_{}.json", std::process::id()));
        fs::write(&path, r#"{"reach": 99}"#).unwrap();
        let e = Config::load(path.to_str()).err().unwrap();
        let _ = fs::remove_file(&path);
        assert!(
            e.to_string().contains("pp_cfg_") && e.to_string().contains("reach"),
            "{e}"
        );
    }

    #[test]
    fn numbers_in_range() {
        for bad in [
            r#"{"reach": 0}"#,
            r#"{"reach": 7.5}"#,
            r#"{"queue_cap": 0}"#,
            r#"{"queue_cap": 100000}"#,
            r#"{"cooldown_s": 18446744073709551615}"#,
            r#"{"anti_afk": {"every_s": 99999999999}}"#,
            r#"{"supplies": {"restock_every_s": 86401}}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let c = Config::parse(r#"{"reach": 4.5, "queue_cap": 256, "cooldown_s": 86400}"#);
        assert!(c.is_ok());
    }

    #[test]
    fn empty_names_and_out_of_range_settings_are_refused() {
        for bad in [
            r#"{"server": ""}"#,
            r#"{"server": "  "}"#,
            r#"{"account": ""}"#,
            r#"{"chambers_file": ""}"#,
            r#"{"auth_cache": ""}"#,
            r#"{"verify_ticks": 0}"#,
            r#"{"anti_afk": {"every_s": 0}}"#,
            r#"{"anti_afk": {"enabled": false, "every_s": 0}}"#,
            r#"{"supplies": {"eat_below": 21}}"#,
            r#"{"auto_look": {"range": -1}}"#,
            r#"{"auto_look": {"range": -0.5}}"#,
            r#"{"view_distance": 1}"#,
            r#"{"view_distance": 33}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        // a float too big for JSON never reaches the range check
        assert!(Config::parse(r#"{"auto_look": {"range": 1e999}}"#).is_err());
        let c = Config::parse(
            r#"{"verify_ticks": 1, "anti_afk": {"every_s": 1}, "supplies": {"eat_below": 20},
                "auto_look": {"range": 0}, "view_distance": 2}"#,
        )
        .unwrap();
        assert_eq!((c.verify_ticks, c.view_distance), (1, 2));
        assert_eq!(Config::parse("{}").unwrap().view_distance, 4, "small");
        assert_eq!(
            Config::parse(r#"{"view_distance": 32}"#)
                .unwrap()
                .view_distance,
            32
        );
    }

    #[test]
    fn an_unused_reason_is_dropped_with_a_warning() {
        let c = Config::parse(
            r#"{"chat": {"messages": {"reasons": {"combat": "fight", "stuck": "lag"}}}}"#,
        )
        .unwrap();
        assert_eq!(c.chat.messages.reasons.stuck, "lag");
        assert_eq!(c.warnings.len(), 1);
        assert!(c.warnings[0].contains("combat"), "{:?}", c.warnings);
        // a typo next to it is still an error
        let typo = r#"{"chat": {"messages": {"reasons": {"combat": "x", "stukc": "y"}}}}"#;
        assert!(Config::parse(typo).is_err());
    }

    #[test]
    fn max_clicks_range() {
        assert!(Config::parse(r#"{"max_clicks": 0}"#).is_err());
        assert_eq!(Config::parse(r#"{"max_clicks": 4}"#).unwrap().max_clicks, 4);
        assert!(Config::parse(r#"{"max_clicks": 5}"#).is_err());
    }

    #[test]
    fn enabled_api_needs_users_with_passwords() {
        let user = "00000000-0000-0000-0000-000000000001";
        assert!(Config::parse(r#"{"api": {"enabled": true}}"#).is_err());
        let empty = format!(r#"{{"api": {{"enabled": true, "users": {{"{user}": ""}}}}}}"#);
        assert!(Config::parse(&empty).is_err());
        let ok = format!(r#"{{"api": {{"enabled": true, "users": {{"{user}": "pw"}}}}}}"#);
        let c = Config::parse(&ok).unwrap();
        assert_eq!(c.api.users[&Uuid::from_u128(1)], "pw");
        // disabled with no users is fine
        assert!(Config::parse(r#"{"api": {"enabled": false}}"#).is_ok());
        // an admin alone is enough
        let c = Config::parse(r#"{"api": {"enabled": true, "admin_password": "x"}}"#).unwrap();
        assert_eq!(c.api.admin_password, "x");
    }

    #[test]
    fn auth_mode() {
        let c = Config::parse("{}").unwrap();
        assert_eq!(c.auth, AuthMode::Offline);
        assert_eq!(c.auth_cache, PathBuf::from("azalea-auth.json"));
        let c = Config::parse(r#"{"auth": "microsoft", "account": "a@b.c"}"#).unwrap();
        assert_eq!(c.auth, AuthMode::Microsoft);
        assert!(Config::parse(r#"{"auth": "mojang"}"#).is_err());
    }

    #[test]
    fn messages_drops_and_supplies() {
        let c = Config::parse("{}").unwrap();
        assert_eq!(c.chat.messages.saved, "pearl saved");
        assert_eq!(c.drop_pearls, 1);
        assert_eq!(c.supplies.barrel, None);
        let c = Config::parse(
            r#"{"chat": {"messages": {"saved": ""}}, "drop_pearls": 0,
                "supplies": {"barrel": [5, -49, 3], "keep_pearls": 8, "eat_below": 0}}"#,
        )
        .unwrap();
        assert!(c.chat.messages.saved.is_empty());
        assert_eq!(c.drop_pearls, 0);
        assert_eq!(c.supplies.barrel, Some(BlockPos::new(5, -49, 3)));
        assert_eq!((c.supplies.keep_pearls, c.supplies.eat_below), (8, 0));
        assert!(Config::parse(r#"{"supplies": {"barell": [0, 0, 0]}}"#).is_err());
        let c = Config::parse(
            r#"{"pearl_limit": 3, "anti_afk": {"every_s": 30}, "auto_look": {"enabled": false},
                "auto_totem": false, "auto_kill": {"enabled": true, "range": 3.0}}"#,
        )
        .unwrap();
        assert_eq!(c.pearl_limit, 3);
        assert_eq!(c.anti_afk.every_s, 30);
        assert!(c.anti_afk.enabled && !c.auto_look.enabled && !c.auto_totem);
        assert!(c.auto_kill.enabled);
    }

    #[test]
    fn webhooks_are_checked() {
        assert!(Config::parse("{}").unwrap().webhooks.is_empty());
        let c = Config::parse(
            r#"{"webhooks": [{"url": "https://discord.com/api/webhooks/1/x", "format": "discord",
                              "events": ["pull_done", "pull_failed"]}]}"#,
        )
        .unwrap();
        assert_eq!(c.webhooks.len(), 1);
        let e = Config::parse(r#"{"webhooks": [{"url": "http://example.com/"}]}"#)
            .err()
            .unwrap();
        assert!(e.to_string().contains("webhooks[0]"), "{e}");
        assert!(
            Config::parse(r#"{"webhooks": [{"url": "https://x.test/", "events": ["typo"]}]}"#)
                .is_err()
        );
    }

    #[test]
    fn attach_is_off_by_default_and_checked() {
        assert!(Config::parse("{}").unwrap().attach.is_none());
        let user = "00000000-0000-0000-0000-000000000001";
        let c = Config::parse(&format!(
            r#"{{"attach": {{"bind": "127.0.0.1:25570", "allow": ["{user}"], "refresh": "off"}}}}"#
        ))
        .unwrap();
        let a = c.attach.unwrap();
        assert_eq!(a.client_auth, ClientAuth::Online);
        assert_eq!(a.allow, [Uuid::from_u128(1)]);
        assert_eq!(a.refresh, RefreshMode::Off);
        // public binds need the switch, offline auth needs loopback
        let e = Config::parse(r#"{"attach": {"bind": "8.8.8.8:25570"}}"#)
            .err()
            .unwrap();
        assert!(e.to_string().contains("not loopback or private"), "{e}");
        assert!(
            Config::parse(r#"{"attach": {"bind": "8.8.8.8:25570", "allow_public_bind": true}}"#)
                .is_ok()
        );
        let e =
            Config::parse(r#"{"attach": {"bind": "10.0.0.2:25570", "client_auth": "offline"}}"#)
                .err()
                .unwrap();
        assert!(e.to_string().contains("offline needs a loopback"), "{e}");
        assert!(Config::parse(r#"{"attach": {"bind": "127.0.0.1:1", "typo": 1}}"#).is_err());
        // attach.refresh = "on" needs view_distance > 2 to oscillate cleanly
        let e = Config::parse(&format!(
            r#"{{"view_distance": 2, "attach": {{"bind": "127.0.0.1:25570", "allow": ["{user}"], "refresh": "on"}}}}"#
        ))
        .err()
        .unwrap();
        assert!(e.to_string().contains("view_distance > 2"), "{e}");
        assert!(
            Config::parse(&format!(
                r#"{{"view_distance": 3, "attach": {{"bind": "127.0.0.1:25570", "allow": ["{user}"], "refresh": "on"}}}}"#
            ))
            .is_ok()
        );
        assert!(
            Config::parse(&format!(
                r#"{{"view_distance": 2, "attach": {{"bind": "127.0.0.1:25570", "allow": ["{user}"], "refresh": "off"}}}}"#
            ))
            .is_ok()
        );
    }

    #[test]
    fn attach_commands_and_chat_prefix() {
        let user = "00000000-0000-0000-0000-000000000001";
        let with = |extra: &str| {
            Config::parse(&format!(
                r#"{{"attach": {{"bind": "127.0.0.1:25570", "allow": ["{user}"] {extra}}}}}"#
            ))
        };
        let c = with("").unwrap();
        let a = c.attach.unwrap();
        assert_eq!(a.chat_prefix, "!");
        assert!(a.commands.contains(&"status".to_owned()));
        assert!(
            !a.commands.iter().any(|c| c == "home"),
            "a server has /home"
        );
        let c = with(r#", "commands": ["status", "afk"], "chat_prefix": "$""#).unwrap();
        let a = c.attach.unwrap();
        assert_eq!((a.commands.len(), a.chat_prefix.as_str()), (2, "$"));
        assert!(
            with(r#", "commands": []"#).is_ok(),
            "none: only /pp and the prefix"
        );
        assert!(with(r#", "chat_prefix": """#).is_ok(), "off");
        assert!(
            with(r#", "commands": ["warp"]"#).is_err(),
            "not a bot command"
        );
        assert!(with(r#", "chat_prefix": "/""#).is_err());
        assert!(with(r#", "chat_prefix": "a b""#).is_err());
        assert!(with(r#", "chat_prefix": "!!!!""#).is_err());
    }

    #[test]
    fn peer_bind_is_tailscale_only() {
        let with = |bind: &str, pw: &str| {
            Config::parse(&format!(
                r#"{{"api": {{"enabled": true, "peer_bind": "{bind}", "peer_password": "{pw}"}}}}"#
            ))
        };
        let pw = "0123456789abcdef";
        assert!(with("100.101.102.103:8097", pw).is_ok());
        assert!(with("[fd7a:115c:a1e0::1]:8097", pw).is_ok());
        assert!(with("0.0.0.0:8097", pw).is_err());
        assert!(with("192.168.1.2:8097", pw).is_err());
        assert!(with("100.128.0.1:8097", pw).is_err());
        assert!(with("100.101.102.103:8097", "short").is_err());
    }

    #[test]
    fn local_files_and_binds_only() {
        assert!(Config::parse(r#"{"chambers_file": "/etc/passwd"}"#).is_err());
        assert!(Config::parse(r#"{"auth_cache": "../x.json"}"#).is_err());
        assert!(Config::parse(r#"{"chambers_file": "data/chambers.json"}"#).is_ok());
        let api = |bind: &str, public: bool| {
            Config::parse(&format!(
                r#"{{"api": {{"enabled": true, "bind": "{bind}", "admin_password": "x", "allow_public_bind": {public}}}}}"#
            ))
        };
        assert!(api("127.0.0.1:8095", false).is_ok());
        assert!(api("100.64.0.1:8095", false).is_ok());
        assert!(api("0.0.0.0:8095", false).is_err());
        assert!(api("0.0.0.0:8095", true).is_ok());
        // a bind that is no address is refused, public or not
        for bad in ["localhost", "0.0.0.0", "127.0.0.1:99999", ":8095", "nope:1"] {
            assert!(api(bad, false).is_err(), "{bad}");
            assert!(api(bad, true).is_err(), "{bad} with allow_public_bind");
        }
        // no local listener is allowed when the peer one is there
        let peer = r#""peer_bind": "100.101.102.103:8097", "peer_password": "0123456789abcdef""#;
        let only_peer = format!(r#"{{"api": {{"enabled": true, "bind": "", {peer}}}}}"#);
        assert!(Config::parse(&only_peer).is_ok());
        // but not none at all, and a peer password needs its listener
        let none = r#"{"api": {"enabled": true, "bind": "", "admin_password": "x"}}"#;
        assert!(Config::parse(none).is_err());
        let no_listener = r#"{"api": {"enabled": true, "admin_password": "x",
                                      "peer_password": "0123456789abcdef"}}"#;
        assert!(Config::parse(no_listener).is_err());
    }

    #[test]
    fn zenith_options_default_to_the_old_behaviour() {
        let c = Config::parse("{}").unwrap();
        let k = &c.auto_kill;
        assert!(!k.enabled && !k.target_players && k.target_hostile && !k.target_neutral);
        assert_eq!(
            (k.attack_delay_ticks, k.weapon_switch, k.raycast),
            (0, true, true)
        );
        let s = &c.supplies;
        assert_eq!(
            (s.eat_below, s.eat_health, s.eat_warning, s.unsafe_food),
            (14, 0, false, false)
        );
        assert!(s.food_list.is_empty());
        assert!(c.auto_totem && c.totem.health == 0 && !c.totem.pop_alert);
        assert!(!c.auto_armor);
        assert_eq!((c.auto_respawn.enabled, c.auto_respawn.delay_ms), (true, 0));
        assert_eq!(
            (c.auto_reconnect.delay_s, c.auto_reconnect.max_attempts),
            (5, 0)
        );
        assert!(c.notify.events.is_empty(), "nobody is pinged by default");
        assert!(c.anti_afk.enabled && c.anti_afk.swing && !c.anti_afk.walk);
        assert!(!c.watches_pops());
    }

    #[test]
    fn zenith_options_parse_and_are_checked() {
        let c = Config::parse(
            r#"{"auto_kill": {"target_players": true, "weapon_type": "sword",
                              "weapon_material": "diamond", "priority": "none"},
                "supplies": {"food_mode": "whitelist", "food_list": ["bread"], "eat_health": 10},
                "totem": {"health": 8, "pop_alert": true},
                "anti_afk": {"rotate": true, "rotate_ticks": 50, "walk": true},
                "auto_armor": true, "auto_respawn": {"delay_ms": 500},
                "auto_reconnect": {"delay_s": 20, "max_attempts": 5},
                "notify": {"events": ["death", "no_totems"]},
                "webhooks": [{"url": "https://x.test/", "format": "discord",
                              "mention": "123456789012345678"}]}"#,
        )
        .unwrap();
        assert!(c.auto_kill.target_players && c.supplies.eat_health == 10);
        assert!(c.watches_pops(), "a pop alert counts the pops");
        assert_eq!(c.webhooks[0].mention, "123456789012345678");
        for bad in [
            r#"{"auto_kill": {"weapon_type": "bow"}}"#,
            r#"{"auto_kill": {"attack_delay_ticks": 500}}"#,
            r#"{"auto_kill": {"targets": true}}"#,
            r#"{"supplies": {"food_list": ["bred"]}}"#,
            r#"{"supplies": {"eat_health": 30}}"#,
            r#"{"totem": {"health": 21}}"#,
            r#"{"anti_afk": {"jump_ticks": 1}}"#,
            r#"{"auto_respawn": {"delay_ms": 70000}}"#,
            r#"{"auto_reconnect": {"delay_s": 0}}"#,
            r#"{"auto_reconnect": {"max_attempts": 99999}}"#,
            r#"{"notify": {"events": ["everyone"]}}"#,
            r#"{"webhooks": [{"url": "https://x.test/", "mention": "@everyone"}]}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn watch_settings_are_checked() {
        let c = Config::parse(r#"{}"#).unwrap();
        assert!(c.ignore.is_empty() && c.stalk.is_empty() && c.queue_warning.is_empty());
        assert!(c.tasks.is_empty());
        assert_eq!(c.session_limit.minutes, 0);
        assert_eq!(c.session_limit.warnings_min, [10, 5, 1]);
        let c = Config::parse(
            r#"{"ignore": ["Steve"], "stalk": ["Alex"], "queue_warning": [50, 5],
                "session_limit": {"minutes": 480},
                "tasks": [{"when": {"kind": "interval", "every_s": 60}, "command": "afk on"}]}"#,
        )
        .unwrap();
        assert_eq!(c.queue_warning, [50, 5]);
        assert_eq!(c.session_limit.minutes, 480);
        assert_eq!(c.tasks.len(), 1);
        // visual_range.ignore is part of ignore
        let c =
            Config::parse(r#"{"ignore": ["Steve"], "visual_range": {"ignore": ["steve", "Old"]}}"#)
                .unwrap();
        assert_eq!(c.ignore, ["Steve", "Old"]);
        for bad in [
            r#"{"ignore": ["not a name"]}"#,
            r#"{"stalk": ["not a name"]}"#,
            r#"{"queue_warning": [0]}"#,
            r#"{"session_limit": {"minutes": 99999}}"#,
            r#"{"session_limit": {"warnings_min": [0]}}"#,
            r#"{"tasks": [{"when": {"kind": "interval", "every_s": 1}, "command": "afk on"}]}"#,
            r#"{"tasks": [{"when": {"kind": "event", "event": "death"}, "command": "restart"}]}"#,
            r#"{"tasks": [{"when": {"kind": "event", "event": "sunrise"}, "command": "status"}]}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn commands_with_secrets_always_go_to_the_bot() {
        let c =
            Config::parse(r#"{"attach": {"bind": "127.0.0.1:25570", "commands": []}}"#).unwrap();
        let names = c.attach.unwrap().app_commands();
        for name in ALWAYS_APP_COMMANDS {
            assert!(names.iter().any(|n| n == name), "{name}");
        }
        let c = Config::parse(
            r#"{"attach": {"bind": "127.0.0.1:25570", "commands": ["status", "webhook"]}}"#,
        )
        .unwrap();
        let names = c.attach.unwrap().app_commands();
        assert_eq!(names.iter().filter(|n| *n == "webhook").count(), 1);
        assert!(names.iter().any(|n| n == "apiuser") && names.iter().any(|n| n == "status"));
    }

    #[test]
    fn the_queue_is_read_for_what_watches_it_and_the_cache_is_not_ours() {
        assert!(!Config::parse("{}").unwrap().reads_queue());
        for on in [
            r#"{"queue_warning": [10]}"#,
            r#"{"stalk": ["Steve"]}"#,
            r#"{"session_limit": {"minutes": 60}}"#,
            r#"{"tasks": [{"when": {"kind": "interval", "every_s": 60}, "command": "afk on"}]}"#,
        ] {
            assert!(Config::parse(on).unwrap().reads_queue(), "{on}");
        }
        for bad in [
            r#"{"auth_cache": "station.json"}"#,
            r#"{"auth_cache": "Station.JSON"}"#,
            r#"{"auth_cache": "config.json"}"#,
            r#"{"auth_cache": "chambers.json"}"#,
            r#"{"chambers_file": "c.json", "auth_cache": "c.json"}"#,
            r#"{"chambers_file": "d/c.json", "auth_cache": "d/station.json"}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        assert!(Config::parse(r#"{"auth_cache": "login.json"}"#).is_ok());
        let c = Config::parse(r#"{"attach": {"bind": "127.0.0.1:25570"}}"#).unwrap();
        let names = c.attach.unwrap().app_commands();
        for name in ["webhook", "webhooks", "hook", "apiuser", "owner", "owners"] {
            assert!(names.iter().any(|n| n == name), "{name}");
        }
    }

    #[test]
    fn chambers_file_collisions_and_peer_password_chars_are_checked() {
        for bad in [
            r#"{"chambers_file": "config.json"}"#,
            r#"{"chambers_file": "Station.JSON"}"#,
            r#"{"chambers_file": "station"}"#,
            r#"{"chambers_file": "data/"}"#,
            r#"{"api": {"peer_bind": "100.64.0.1:8096", "peer_password": "éééééééé"}}"#,
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let many_a: Vec<String> = (0..150).map(|i| format!("p{i}")).collect();
        let many_b: Vec<String> = (150..300).map(|i| format!("p{i}")).collect();
        let json = serde_json::json!({
            "ignore": many_a,
            "visual_range": {"ignore": many_b},
        })
        .to_string();
        assert!(Config::parse(&json).is_err(), "combined ignore > 256");
    }

    #[test]
    fn scrub_handles_expected_marker_inside_unknown_variant() {
        let s = scrub("unknown variant `a`, expected secret`, expected `online` or `offline`");
        assert!(!s.contains("secret"), "{s}");
        assert_eq!(s, "unknown value, expected `online` or `offline`");
    }
}
