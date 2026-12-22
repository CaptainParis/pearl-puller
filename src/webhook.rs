//! Webhooks: the bot POSTs a JSON message to each configured URL when
//! something happens (a pull is queued, done or failed, a chamber is found
//! or forgotten, a client attaches or detaches, the bot connects or drops, a
//! player enters or leaves its view, the bot dies, a totem pops). A Discord
//! webhook with a `mention` pings it for the events in `notify.events`.
//!
//! Sending never blocks the bot: events go through a bounded queue to one
//! task per URL, and when a queue is full the event is dropped (and
//! counted in the log). The URL is never logged, since a Discord webhook
//! URL is its own password.

use std::{fmt, net::IpAddr, time::Duration};

use azalea::BlockPos;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

/// How many events wait per URL before new ones are dropped.
const QUEUE: usize = 64;
/// Per request, connecting included.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The one HTTP client of the bot (a clone shares its connections and TLS
/// setup). It follows no redirects; each request sets its own timeout.
pub fn http_client() -> reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("an HTTP client with these settings always builds")
    });
    CLIENT.clone()
}
/// Tries per event (the first send and the retries).
const TRIES: u32 = 3;
/// The longest a rate limit (429) may make us wait before a retry.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);
/// The most a Discord message's `content` may hold (Discord refuses more
/// with a 400), counted the way Discord does, in UTF-16 units.
const DISCORD_MAX_CONTENT: usize = 2000;
/// The most of an answer's body read before the connection is given up
/// instead of kept for the next event.
const MAX_DRAIN: usize = 16 * 1024;

/// Which events a webhook gets. Empty means all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Connected,
    Disconnected,
    PullQueued,
    PullDone,
    PullFailed,
    ChamberAdded,
    ChamberForgotten,
    Attached,
    Detached,
    Spectator,
    PlayerEntered,
    PlayerLeft,
    AutoDisconnect,
    Death,
    TotemPop,
    NoTotems,
    NoFood,
    Stalk,
    QueueWarning,
    SessionLimit,
    /// What `webhook test` sends; it goes to the one webhook, whatever its
    /// `events`.
    Test,
}

impl Kind {
    pub const ALL: [Kind; 21] = [
        Kind::Connected,
        Kind::Disconnected,
        Kind::PullQueued,
        Kind::PullDone,
        Kind::PullFailed,
        Kind::ChamberAdded,
        Kind::ChamberForgotten,
        Kind::Attached,
        Kind::Detached,
        Kind::Spectator,
        Kind::PlayerEntered,
        Kind::PlayerLeft,
        Kind::AutoDisconnect,
        Kind::Death,
        Kind::TotemPop,
        Kind::NoTotems,
        Kind::NoFood,
        Kind::Stalk,
        Kind::QueueWarning,
        Kind::SessionLimit,
        Kind::Test,
    ];

    /// The event's name in the config (`pull_done`).
    pub fn name(self) -> &'static str {
        match self {
            Kind::Connected => "connected",
            Kind::Disconnected => "disconnected",
            Kind::PullQueued => "pull_queued",
            Kind::PullDone => "pull_done",
            Kind::PullFailed => "pull_failed",
            Kind::ChamberAdded => "chamber_added",
            Kind::ChamberForgotten => "chamber_forgotten",
            Kind::Attached => "attached",
            Kind::Detached => "detached",
            Kind::Spectator => "spectator",
            Kind::PlayerEntered => "player_entered",
            Kind::PlayerLeft => "player_left",
            Kind::AutoDisconnect => "auto_disconnect",
            Kind::Death => "death",
            Kind::TotemPop => "totem_pop",
            Kind::NoTotems => "no_totems",
            Kind::NoFood => "no_food",
            Kind::Stalk => "stalk",
            Kind::QueueWarning => "queue_warning",
            Kind::SessionLimit => "session_limit",
            Kind::Test => "test",
        }
    }

    /// The event a word names (`pull_done`, `pull-done`, any case).
    pub fn parse(word: &str) -> Option<Self> {
        let word = word.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL.into_iter().find(|k| k.name() == word)
    }
}

/// `json` sends the event as it is; `discord` sends a Discord message
/// (`{"content": ...}`) that pings only the webhook's `mention`, and only
/// for the events in `notify.events`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Json,
    Discord,
}

// no Debug: the URL is a secret
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    /// `https://...`, or `http://` to a loopback address (for testing).
    pub url: String,
    #[serde(default)]
    pub format: Format,
    #[serde(default)]
    pub events: Vec<Kind>,
    /// Send chamber coordinates. Off by default: a webhook (a Discord
    /// channel) is easy to leak.
    #[serde(default)]
    pub coords: bool,
    /// Who a `discord` message pings (see [`Mention`]), for the events in
    /// `notify.events`. Empty pings nobody.
    #[serde(default)]
    pub mention: String,
}

/// Who a Discord message pings: user and role ids only, never everyone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mention {
    text: String,
    users: Vec<String>,
    roles: Vec<String>,
}

/// The most mentions one webhook has.
const MAX_MENTIONS: usize = 5;

fn snowflake(s: &str) -> bool {
    (17..=20).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u64>().is_ok()
}

impl Mention {
    /// Words that are a role id (`123...`), `<@user id>`, `<@!user id>` or
    /// `<@&role id>`. `@everyone` and `@here` are refused. Empty is no one.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut out = Self::default();
        let words: Vec<&str> = spec.split_whitespace().collect();
        if words.len() > MAX_MENTIONS {
            return Err(format!("at most {MAX_MENTIONS} mentions"));
        }
        let mut shown = Vec::new();
        for w in words {
            let inner = w.strip_prefix("<@").and_then(|r| r.strip_suffix('>'));
            let (kind, id) = match inner {
                Some(r) => match r.strip_prefix('&') {
                    Some(id) => ('&', id),
                    None => ('@', r.strip_prefix('!').unwrap_or(r)),
                },
                None => ('&', w),
            };
            if !snowflake(id) {
                return Err(
                    "mention must be a role id, <@user id> or <@&role id> (no @everyone or @here)"
                        .to_owned(),
                );
            }
            let list = if kind == '&' {
                &mut out.roles
            } else {
                &mut out.users
            };
            if !list.iter().any(|i| i == id) {
                list.push(id.to_owned());
                shown.push(if kind == '&' {
                    format!("<@&{id}>")
                } else {
                    format!("<@{id}>")
                });
            }
        }
        out.text = shown.join(" ");
        Ok(out)
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The text that starts the message.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Discord's `allowed_mentions`: only these ids may ping.
    fn allowed(&self) -> Value {
        json!({ "parse": [], "users": self.users, "roles": self.roles })
    }
}

/// The events whose messages ping (`notify.events`): none by default.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Notify {
    pub events: Vec<Kind>,
}

impl WebhookConfig {
    /// Refuse URLs that would send events in plaintext over a network.
    pub fn check(&self) -> Result<(), String> {
        Mention::parse(&self.mention).map_err(|e| format!("mention: {e}"))?;
        let url = reqwest::Url::parse(&self.url).map_err(|_| "not a valid URL".to_owned())?;
        match url.scheme() {
            "https" => Ok(()),
            "http" => {
                let host = url.host_str().unwrap_or_default();
                let host = host.trim_start_matches('[').trim_end_matches(']');
                let loopback =
                    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
                if loopback {
                    Ok(())
                } else {
                    Err("http:// is only allowed to a loopback address; use https://".to_owned())
                }
            }
            _ => Err("the URL must start with https:// (or http:// to loopback)".to_owned()),
        }
    }

    fn wants(&self, kind: Kind) -> bool {
        self.events.is_empty() || self.events.contains(&kind)
    }

    /// Whether the message for `kind` pings, given `notify.events`.
    pub fn pings(&self, kind: Kind, notify: &[Kind]) -> bool {
        self.format == Format::Discord && !self.mention.trim().is_empty() && notify.contains(&kind)
    }
}

/// Something that happened, as the webhook's JSON body.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Connected {
        bot: String,
    },
    Disconnected {
        bot: String,
        reason: Option<String>,
    },
    PullQueued {
        player: String,
        uuid: Uuid,
        /// 1 is next.
        place: usize,
        /// `whisper`, `public_chat` or `api`.
        via: &'static str,
    },
    PullDone {
        player: String,
        uuid: Uuid,
        trapdoor: BlockPos,
    },
    PullFailed {
        player: String,
        uuid: Uuid,
        trapdoor: BlockPos,
        /// A stable key, like `owner_left` or `pearl_missing`.
        reason: &'static str,
        /// The reason in words.
        message: &'static str,
    },
    ChamberAdded {
        owner: Uuid,
        owner_name: Option<String>,
        trapdoor: BlockPos,
    },
    ChamberForgotten {
        owner: Uuid,
        trapdoor: BlockPos,
        label: Option<String>,
        /// `forget`, `trapdoor_gone`, `pearl_gone` or `mixed_owners`.
        why: &'static str,
    },
    Attached {
        player: String,
        uuid: Uuid,
    },
    Detached,
    /// A client started or stopped watching the bot.
    Spectator {
        player: String,
        uuid: Uuid,
        joined: bool,
    },
    PlayerEntered {
        player: String,
        uuid: Uuid,
        /// Where they appeared; left out without `coords`.
        position: BlockPos,
    },
    PlayerLeft {
        player: String,
        uuid: Uuid,
    },
    /// The bot left the server by itself.
    AutoDisconnect {
        /// `health`, `totem_pop`, `unknown_player` or `thunder`.
        reason: &'static str,
        /// The reason in words.
        message: String,
        /// Seconds until it rejoins; none if it stays offline.
        reconnect_s: Option<u64>,
    },
    /// The bot died.
    Death {
        bot: String,
    },
    /// The bot's totem popped.
    TotemPop {
        left: u32,
    },
    /// The bot's totem popped and it has no more.
    NoTotems,
    /// The bot should eat and has nothing it may eat.
    NoFood {
        food: u32,
    },
    /// A stalked player joined or left the server.
    Stalk {
        player: String,
        uuid: Uuid,
        /// `joined` or `left`.
        action: &'static str,
    },
    /// The queue reached a position set in `queue_warning`.
    QueueWarning {
        queue_position: u32,
        /// The `queue_warning` entry that was passed.
        threshold: u32,
    },
    /// The session time limit is near.
    SessionLimit {
        minutes_left: u32,
    },
    Test {
        bot: String,
    },
}

impl Event {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Connected { .. } => Kind::Connected,
            Self::Disconnected { .. } => Kind::Disconnected,
            Self::PullQueued { .. } => Kind::PullQueued,
            Self::PullDone { .. } => Kind::PullDone,
            Self::PullFailed { .. } => Kind::PullFailed,
            Self::ChamberAdded { .. } => Kind::ChamberAdded,
            Self::ChamberForgotten { .. } => Kind::ChamberForgotten,
            Self::Attached { .. } => Kind::Attached,
            Self::Detached => Kind::Detached,
            Self::Spectator { .. } => Kind::Spectator,
            Self::PlayerEntered { .. } => Kind::PlayerEntered,
            Self::PlayerLeft { .. } => Kind::PlayerLeft,
            Self::AutoDisconnect { .. } => Kind::AutoDisconnect,
            Self::Death { .. } => Kind::Death,
            Self::TotemPop { .. } => Kind::TotemPop,
            Self::NoTotems => Kind::NoTotems,
            Self::NoFood { .. } => Kind::NoFood,
            Self::Stalk { .. } => Kind::Stalk,
            Self::QueueWarning { .. } => Kind::QueueWarning,
            Self::SessionLimit { .. } => Kind::SessionLimit,
            Self::Test { .. } => Kind::Test,
        }
    }

    /// The body for this format. `time` is Unix seconds. Without `coords`
    /// the trapdoor and position are left out.
    #[cfg(test)]
    pub fn body(&self, format: Format, time: u64, coords: bool) -> Value {
        self.body_for(format, time, coords, None)
    }

    /// [`Self::body`], a `discord` message starting with `mention` (the
    /// JSON format never has one).
    pub fn body_for(
        &self,
        format: Format,
        time: u64,
        coords: bool,
        mention: Option<&Mention>,
    ) -> Value {
        match format {
            Format::Json => {
                let mut v = serde_json::to_value(self).unwrap_or_default();
                v["time"] = json!(time);
                if !coords && let Some(o) = v.as_object_mut() {
                    o.remove("trapdoor");
                    o.remove("position");
                }
                v
            }
            // `parse: []` stops every @mention, labels and names included;
            // only the ids of `mention` are let through
            Format::Discord => match mention.filter(|m| !m.is_empty()) {
                Some(m) => {
                    let room = DISCORD_MAX_CONTENT - m.text().encode_utf16().count() - 1;
                    json!({
                        "content": format!(
                            "{} {}",
                            m.text(),
                            discord_content(&Text(self, coords).to_string(), room)
                        ),
                        "allowed_mentions": m.allowed(),
                    })
                }
                None => json!({
                    "content": discord_content(
                        &Text(self, coords).to_string(),
                        DISCORD_MAX_CONTENT,
                    ),
                    "allowed_mentions": { "parse": [] },
                }),
            },
        }
    }
}

/// An event as one line of text, with or without coordinates.
struct Text<'a>(&'a Event, bool);

impl fmt::Display for Text<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let coords = self.1;
        let at = |p: &BlockPos| {
            if coords {
                format!(" at {} {} {}", p.x, p.y, p.z)
            } else {
                String::new()
            }
        };
        match self.0 {
            Event::Connected { bot } => write!(f, "{bot} connected"),
            Event::Disconnected { bot, reason } => match reason {
                Some(r) => write!(f, "{bot} disconnected: {r}"),
                None => write!(f, "{bot} disconnected"),
            },
            Event::PullQueued {
                player, place, via, ..
            } => write!(f, "pull for {player} queued ({via}), number {place}"),
            Event::PullDone {
                player, trapdoor, ..
            } => write!(f, "pulled {player}'s pearl{}", at(trapdoor)),
            Event::PullFailed {
                player,
                trapdoor,
                message,
                ..
            } => write!(f, "pull for {player}{} failed: {message}", at(trapdoor)),
            Event::ChamberAdded {
                owner,
                owner_name,
                trapdoor,
            } => {
                let who = owner_name.clone().unwrap_or_else(|| owner.to_string());
                write!(f, "new chamber for {who}{}", at(trapdoor))
            }
            Event::ChamberForgotten {
                owner,
                trapdoor,
                label,
                why,
            } => {
                let label = label
                    .as_deref()
                    .map(|l| format!(" ({l})"))
                    .unwrap_or_default();
                write!(f, "forgot chamber{label} of {owner}{}: {why}", at(trapdoor))
            }
            Event::Attached { player, .. } => write!(f, "{player} attached to the bot"),
            Event::Detached => write!(f, "the attached client left"),
            Event::Spectator { player, joined, .. } => write!(
                f,
                "{player} {} the bot",
                if *joined {
                    "is watching"
                } else {
                    "stopped watching"
                }
            ),
            Event::PlayerEntered {
                player, position, ..
            } => write!(f, "{player} entered visual range{}", at(position)),
            Event::PlayerLeft { player, .. } => write!(f, "{player} left visual range"),
            Event::AutoDisconnect {
                message,
                reconnect_s,
                ..
            } => match reconnect_s {
                Some(s) => write!(f, "auto disconnect: {message}, rejoining in {s}s"),
                None => write!(f, "auto disconnect: {message}, staying offline"),
            },
            Event::Death { bot } => write!(f, "{bot} died"),
            Event::TotemPop { left } => write!(f, "totem popped, {left} left"),
            Event::NoTotems => write!(f, "out of totems"),
            Event::NoFood { food } => write!(f, "out of food (food level {food})"),
            Event::Stalk { player, action, .. } => write!(f, "{player} {action} the server"),
            Event::QueueWarning {
                queue_position,
                threshold,
            } => write!(f, "queue position {queue_position} (passed {threshold})"),
            Event::SessionLimit { minutes_left } => {
                write!(f, "the session time limit is {minutes_left} min away")
            }
            Event::Test { bot } => write!(f, "test message from {bot}"),
        }
    }
}

/// A Discord message's content: `s` with Discord's markdown escaped, so
/// names and labels show as written, cut to `max` units with an
/// ellipsis (a server's disconnect reason can be any length). The cut never
/// falls between a backslash and what it escapes.
fn discord_content(s: &str, max: usize) -> String {
    const ELLIPSIS: char = '…';
    // room for the ellipsis, should it be needed
    let limit = max.saturating_sub(ELLIPSIS.len_utf16());
    let mut out = String::with_capacity(s.len().min(max));
    let mut units = 0;
    // where the text is cut if it turns out too long, in bytes of `out`
    let mut cut = None;
    for c in s.chars() {
        let escaped = matches!(
            c,
            '\\' | '*' | '_' | '~' | '`' | '|' | '>' | '#' | '-' | '[' | ']' | '(' | ')'
        );
        let width = c.len_utf16() + usize::from(escaped);
        if cut.is_none() && units + width > limit {
            cut = Some(out.len());
        }
        if units + width > max {
            out.truncate(cut.unwrap_or(0));
            out.push(ELLIPSIS);
            return out;
        }
        if escaped {
            out.push('\\');
        }
        out.push(c);
        units += width;
    }
    out
}

type Hook = (WebhookConfig, mpsc::Sender<(Event, u64, bool)>);

/// The senders, one per configured URL. Cheap to clone.
#[derive(Clone, Default)]
pub struct Webhooks {
    // shared: the bot's state is cloned for every event it handles; swapped
    // whole when config.json changes
    hooks: std::sync::Arc<parking_lot::RwLock<std::sync::Arc<[Hook]>>>,
    /// `notify.events`: the events that ping.
    pings: std::sync::Arc<parking_lot::RwLock<std::sync::Arc<[Kind]>>>,
}

impl Webhooks {
    /// Start one sending task per URL. Needs a Tokio runtime, unless there
    /// are no URLs: then nothing is started, and no HTTP client (with its
    /// TLS root certificates) is built at all.
    pub fn start(configs: &[WebhookConfig]) -> Self {
        let hooks = Self::default();
        hooks.reload(configs);
        hooks
    }

    /// The events that ping from now on (`notify.events`).
    pub fn set_pings(&self, kinds: &[Kind]) {
        *self.pings.write() = kinds.into();
    }

    /// Use `configs` from now on. The old senders are dropped, so their
    /// tasks end once they have sent what they hold.
    pub fn reload(&self, configs: &[WebhookConfig]) {
        *self.hooks.write() = Self::spawn(configs);
    }

    fn spawn(configs: &[WebhookConfig]) -> std::sync::Arc<[Hook]> {
        if configs.is_empty() {
            return std::sync::Arc::new([]);
        }
        let client = http_client();
        let hooks = configs
            .iter()
            .enumerate()
            .map(|(i, cfg)| {
                let (tx, rx) = mpsc::channel(QUEUE);
                tokio::spawn(deliver(i, cfg.clone(), client.clone(), rx));
                (cfg.clone(), tx)
            })
            .collect::<Vec<_>>();
        hooks.into()
    }

    /// Queue a test event for webhook `index` alone (it ignores `events`).
    pub fn send_test(&self, index: usize, bot: String) -> Result<(), SendTestError> {
        let hooks = self.hooks.read().clone();
        let Some((cfg, tx)) = hooks.get(index) else {
            return Err(SendTestError::NoSuchWebhook);
        };
        let ping = cfg.pings(Kind::Test, &self.pings.read());
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        tx.try_send((Event::Test { bot }, time, ping))
            .map_err(|_| SendTestError::QueueFull)
    }

    /// Queue `event` for every webhook that wants it. Never blocks.
    pub fn send(&self, event: Event) {
        let hooks = self.hooks.read().clone();
        if hooks.is_empty() {
            return;
        }
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let pings = self.pings.read().clone();
        for (i, (cfg, tx)) in hooks.iter().enumerate() {
            let ping = cfg.pings(event.kind(), &pings);
            if cfg.wants(event.kind()) && tx.try_send((event.clone(), time, ping)).is_err() {
                println!(
                    "webhook {i}: queue full, dropped a {:?} event",
                    event.kind()
                );
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendTestError {
    NoSuchWebhook,
    QueueFull,
}

/// Send one URL's events in order. Retries a 429 (after the wait it asks
/// for, at most [`MAX_RETRY_WAIT`]), a 5xx or a network error, [`TRIES`]
/// times in all; any other answer is final.
async fn deliver(
    i: usize,
    cfg: WebhookConfig,
    client: reqwest::Client,
    mut rx: mpsc::Receiver<(Event, u64, bool)>,
) {
    let parsed_mention = Mention::parse(&cfg.mention).ok();
    while let Some((event, time, ping)) = rx.recv().await {
        let mention = ping.then_some(parsed_mention.as_ref()).flatten();
        let body = event.body_for(cfg.format, time, cfg.coords, mention);
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
        for attempt in 1..=TRIES {
            let wait = match client
                .post(&cfg.url)
                .header("content-type", "application/json")
                .timeout(TIMEOUT)
                .body(bytes.clone())
                .send()
                .await
            {
                Ok(res) if res.status().is_success() => {
                    drain(res).await;
                    break;
                }
                Ok(res) if res.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    let wait = retry_after(&res).unwrap_or(Duration::from_secs(2));
                    drain(res).await;
                    wait
                }
                Ok(res) if res.status().is_server_error() => {
                    drain(res).await;
                    Duration::from_secs(2)
                }
                Ok(res) => {
                    println!(
                        "webhook {i}: {:?} refused with {}",
                        event.kind(),
                        res.status()
                    );
                    drain(res).await;
                    break;
                }
                // reqwest's error text can hold the URL: don't print it
                Err(e) => {
                    let what = if e.is_timeout() {
                        "timed out"
                    } else {
                        "failed"
                    };
                    println!("webhook {i}: sending {:?} {what}", event.kind());
                    Duration::from_secs(2)
                }
            };
            if attempt == TRIES {
                println!("webhook {i}: gave up on a {:?} event", event.kind());
                break;
            }
            tokio::time::sleep(wait.min(MAX_RETRY_WAIT)).await;
        }
    }
}

/// Read a small answer to its end, so the connection goes back to the pool
/// and the next event doesn't pay for a new TLS handshake. An answer over
/// [`MAX_DRAIN`] isn't read out: its connection is dropped instead.
async fn drain(mut res: reqwest::Response) {
    let mut read = 0;
    while let Ok(Some(chunk)) = res.chunk().await {
        read += chunk.len();
        if read > MAX_DRAIN {
            return;
        }
    }
}

/// The `Retry-After` header, in seconds.
fn retry_after(res: &reqwest::Response) -> Option<Duration> {
    let secs: f64 = res
        .headers()
        .get("retry-after")?
        .to_str()
        .ok()?
        .parse()
        .ok()?;
    Duration::try_from_secs_f64(secs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook(url: &str) -> WebhookConfig {
        WebhookConfig {
            url: url.to_owned(),
            format: Format::Json,
            events: vec![],
            coords: false,
            mention: String::new(),
        }
    }

    #[test]
    fn only_https_or_loopback_http() {
        assert!(hook("https://discord.com/api/webhooks/1/x").check().is_ok());
        assert!(hook("http://127.0.0.1:8096/hook").check().is_ok());
        assert!(hook("http://localhost:8096/").check().is_ok());
        assert!(hook("http://[::1]:8096/").check().is_ok());
        assert!(hook("http://example.com/hook").check().is_err());
        assert!(hook("http://10.0.0.2/hook").check().is_err());
        assert!(hook("ftp://127.0.0.1/").check().is_err());
        assert!(hook("not a url").check().is_err());
    }

    #[test]
    fn event_filter() {
        let mut h = hook("https://x.test/");
        assert!(h.wants(Kind::PullDone), "empty means all");
        h.events = vec![Kind::PullFailed];
        assert!(!h.wants(Kind::PullDone));
        assert!(h.wants(Kind::PullFailed));
    }

    #[test]
    fn json_body_is_tagged_and_timed() {
        let e = Event::PullDone {
            player: "Notch".into(),
            uuid: Uuid::from_u128(1),
            trapdoor: BlockPos::new(1, 64, -2),
        };
        let v = e.body(Format::Json, 1234, true);
        assert_eq!(v["event"], "pull_done");
        assert_eq!(v["player"], "Notch");
        assert_eq!(v["time"], 1234);
        assert_eq!(v["trapdoor"], json!([1, 64, -2]));
        assert_eq!(e.kind(), Kind::PullDone);
        // coordinates only when asked for
        let v = e.body(Format::Json, 1234, false);
        assert!(v.get("trapdoor").is_none());
        let d = e.body(Format::Discord, 0, false);
        assert!(!d["content"].as_str().unwrap().contains("64"), "{d}");
    }

    #[test]
    fn a_spectator_event_names_who_came_or_went() {
        let e = Event::Spectator {
            player: "Notch".into(),
            uuid: Uuid::from_u128(1),
            joined: true,
        };
        assert_eq!(e.kind(), Kind::Spectator);
        let v = e.body(Format::Json, 5, false);
        assert_eq!(v["event"], "spectator");
        assert_eq!(
            (v["player"].as_str(), v["joined"].as_bool()),
            (Some("Notch"), Some(true))
        );
        assert_eq!(Kind::parse("spectator"), Some(Kind::Spectator));
        let gone = Event::Spectator {
            player: "Notch".into(),
            uuid: Uuid::from_u128(1),
            joined: false,
        };
        let d = gone.body(Format::Discord, 0, false);
        assert!(
            d["content"].as_str().unwrap().contains("stopped watching"),
            "{d}"
        );
    }

    #[test]
    fn auto_disconnect_has_a_reason_and_no_coordinates() {
        let e = Event::AutoDisconnect {
            reason: "health",
            message: "health 4 (at or below 6)".into(),
            reconnect_s: Some(300),
        };
        assert_eq!(e.kind(), Kind::AutoDisconnect);
        for coords in [false, true] {
            let v = e.body(Format::Json, 9, coords);
            assert_eq!(v["event"], "auto_disconnect");
            assert_eq!(v["reason"], "health");
            assert_eq!(v["reconnect_s"], 300);
            assert!(
                v.get("position").is_none() && v.get("trapdoor").is_none(),
                "{v}"
            );
        }
        let never = Event::AutoDisconnect {
            reason: "thunder",
            message: "thunder".into(),
            reconnect_s: None,
        };
        assert!(never.body(Format::Json, 9, false)["reconnect_s"].is_null());
        let d = never.body(Format::Discord, 1, true);
        assert!(d["content"].as_str().unwrap().contains("staying offline"));
    }

    #[test]
    fn player_events_carry_no_position_unless_allowed() {
        let e = Event::PlayerEntered {
            player: "Ann".into(),
            uuid: Uuid::from_u128(1),
            position: BlockPos::new(11, 64, -22),
        };
        assert_eq!(e.kind(), Kind::PlayerEntered);
        let v = e.body(Format::Json, 1, true);
        assert_eq!(v["event"], "player_entered");
        assert_eq!(v["uuid"], json!(Uuid::from_u128(1)));
        assert_eq!(v["position"], json!([11, 64, -22]));
        let v = e.body(Format::Json, 1, false);
        assert_eq!(v["player"], "Ann");
        assert!(v.get("position").is_none(), "{v}");
        let d = e.body(Format::Discord, 1, false);
        let text = d["content"].as_str().unwrap();
        assert!(text.contains("Ann") && !text.contains("11") && !text.contains("22"));
        let d = e.body(Format::Discord, 1, true);
        assert!(d["content"].as_str().unwrap().contains("11 64"), "{d}");
        let left = Event::PlayerLeft {
            player: "Ann".into(),
            uuid: Uuid::from_u128(1),
        };
        assert_eq!(left.body(Format::Json, 1, true)["event"], "player_left");
        let only_left = WebhookConfig {
            url: "https://example.com/x".into(),
            format: Format::Json,
            events: vec![Kind::PlayerLeft],
            coords: false,
            mention: String::new(),
        };
        assert!(only_left.wants(Kind::PlayerLeft) && !only_left.wants(Kind::PlayerEntered));
    }

    #[test]
    fn a_failed_pull_has_a_key_and_a_message() {
        let e = Event::PullFailed {
            player: "Notch".into(),
            uuid: Uuid::from_u128(1),
            trapdoor: BlockPos::new(1, 64, -2),
            reason: "owner_left",
            message: "you left",
        };
        let v = e.body(Format::Json, 1, false);
        assert_eq!(v["reason"], "owner_left");
        assert_eq!(v["message"], "you left");
        let d = e.body(Format::Discord, 1, false);
        assert!(
            d["content"].as_str().unwrap().ends_with("failed: you left"),
            "{d}"
        );
    }

    #[test]
    fn discord_body_never_pings_and_escapes_markdown() {
        let e = Event::ChamberForgotten {
            owner: Uuid::from_u128(1),
            trapdoor: BlockPos::new(0, 64, 0),
            label: Some("@everyone **hi**".into()),
            why: "forget",
        };
        let v = e.body(Format::Discord, 0, true);
        assert_eq!(v["allowed_mentions"]["parse"], json!([]));
        let content = v["content"].as_str().unwrap();
        assert!(content.contains(r"\*\*hi\*\*"), "{content}");
        assert!(v.get("event").is_none());
    }

    /// Discord refuses a message over 2000 characters, so a long disconnect
    /// reason is cut (and says so), never sent whole.
    #[test]
    fn discord_content_is_cut_to_2000() {
        let units = |s: &str| s.encode_utf16().count();
        let content = |reason: String| {
            let e = Event::Disconnected {
                bot: "Bot".into(),
                reason: Some(reason),
            };
            let body = e.body(Format::Discord, 0, false);
            body["content"].as_str().unwrap().to_owned()
        };
        // short: untouched
        assert_eq!(content("bye".into()), "Bot disconnected: bye");
        // exactly at the limit: whole, no ellipsis
        let prefix = "Bot disconnected: ".len();
        let fits = content("x".repeat(DISCORD_MAX_CONTENT - prefix));
        assert_eq!(units(&fits), DISCORD_MAX_CONTENT);
        assert!(fits.ends_with('x'));
        // one more: cut, with an ellipsis, still inside the limit
        let cut = content("x".repeat(DISCORD_MAX_CONTENT - prefix + 1));
        assert_eq!(units(&cut), DISCORD_MAX_CONTENT);
        assert!(cut.ends_with("x…"), "{}", &cut[cut.len() - 8..]);
        // escapes count, and a cut never leaves a backslash on its own
        let stars = content("*".repeat(5000));
        assert!(units(&stars) <= DISCORD_MAX_CONTENT);
        assert!(stars.ends_with("\\*…"), "{}", &stars[stars.len() - 8..]);
        // characters outside the BMP count twice, as Discord counts them
        let emoji = content("🙂".repeat(3000));
        assert!(units(&emoji) <= DISCORD_MAX_CONTENT);
        assert!(emoji.ends_with("🙂…"));
        // the JSON format is never cut
        let long = Event::Disconnected {
            bot: "Bot".into(),
            reason: Some("y".repeat(5000)),
        };
        let json = long.body(Format::Json, 0, false);
        assert_eq!(json["reason"].as_str().unwrap().len(), 5000);
    }

    /// No webhooks: nothing is started (this test has no Tokio runtime, and
    /// would panic on a spawn), and sending is a no-op.
    #[test]
    fn no_webhooks_start_nothing() {
        let hooks = Webhooks::start(&[]);
        assert!(hooks.hooks.read().is_empty());
        hooks.send(Event::Detached);
    }

    #[test]
    fn kinds_parse_from_config_names() {
        let k: Vec<Kind> =
            serde_json::from_str(r#"["pull_done", "chamber_added", "attached"]"#).unwrap();
        assert_eq!(k, [Kind::PullDone, Kind::ChamberAdded, Kind::Attached]);
        assert!(serde_json::from_str::<Kind>(r#""typo""#).is_err());
    }

    /// End to end against a local listener: one event, one POST, the JSON
    /// body as `body` builds it.
    #[tokio::test]
    async fn posts_the_event_to_the_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        let hooks = Webhooks::start(&[hook(&url)]);
        hooks.send(Event::Detached);
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = vec![0; 4096];
        let mut got = Vec::new();
        // read until the JSON body has arrived
        while !String::from_utf8_lossy(&got).contains('}') {
            let n = sock.read(&mut buf).await.unwrap();
            assert!(n > 0, "closed early");
            got.extend_from_slice(&buf[..n]);
        }
        sock.write_all(b"HTTP/1.1 204 No Content\r\ncontent-length: 0\r\n\r\n")
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&got);
        assert!(text.starts_with("POST /hook "), "{text}");
        assert!(text.contains(r#""event":"detached""#), "{text}");
    }

    const ROLE: &str = "123456789012345678";
    const USER: &str = "223456789012345678";

    #[test]
    fn mentions_are_ids_never_everyone() {
        assert!(Mention::parse("").unwrap().is_empty());
        let m = Mention::parse(&format!("{ROLE} <@{USER}> <@!{USER}> <@&{ROLE}>")).unwrap();
        assert_eq!(m.text(), format!("<@&{ROLE}> <@{USER}>"), "no repeats");
        for bad in ["@everyone", "@here", "everyone", "<@12>", "<@&abc>", "123"] {
            assert!(Mention::parse(bad).is_err(), "{bad}");
        }
        let many = [ROLE; MAX_MENTIONS + 1].join(" ");
        assert!(Mention::parse(&many).is_err());
        let mut h = hook("https://x.test/");
        h.mention = "@everyone".into();
        assert!(h.check().unwrap_err().starts_with("mention:"));
        h.mention = ROLE.into();
        assert!(h.check().is_ok());
    }

    #[test]
    fn only_discord_gets_the_mention_and_only_for_listed_events() {
        let mut h = hook("https://x.test/");
        h.mention = ROLE.into();
        let notify = [Kind::Death, Kind::TotemPop];
        assert!(!h.pings(Kind::Death, &notify), "json never pings");
        h.format = Format::Discord;
        assert!(h.pings(Kind::Death, &notify));
        assert!(!h.pings(Kind::PullDone, &notify));
        assert!(!h.pings(Kind::Death, &[]), "nobody by default");
        h.mention.clear();
        assert!(!h.pings(Kind::Death, &notify), "no mention set");
    }

    #[test]
    fn a_ping_starts_the_message_and_lets_only_its_ids_through() {
        let e = Event::Death {
            bot: "@everyone".into(),
        };
        let m = Mention::parse(&format!("{ROLE} <@{USER}>")).unwrap();
        let v = e.body_for(Format::Discord, 0, false, Some(&m));
        let text = v["content"].as_str().unwrap();
        assert!(
            text.starts_with(&format!("<@&{ROLE}> <@{USER}> ")),
            "{text}"
        );
        assert!(text.ends_with("everyone died"), "{text}");
        assert_eq!(v["allowed_mentions"]["parse"], json!([]));
        assert_eq!(v["allowed_mentions"]["roles"], json!([ROLE]));
        assert_eq!(v["allowed_mentions"]["users"], json!([USER]));
        // without one, as before: nobody
        let v = e.body_for(Format::Discord, 0, false, None);
        assert_eq!(v["allowed_mentions"], json!({ "parse": [] }));
        // the JSON format has no mention
        let v = e.body_for(Format::Json, 0, false, Some(&m));
        assert!(v.get("content").is_none() && v["event"] == "death");
        // the message still fits Discord's limit with the mention in it
        let long = Event::Disconnected {
            bot: "Bot".into(),
            reason: Some("x".repeat(5000)),
        };
        let v = long.body_for(Format::Discord, 0, false, Some(&m));
        assert!(v["content"].as_str().unwrap().encode_utf16().count() <= DISCORD_MAX_CONTENT);
    }

    #[test]
    fn the_new_events_have_keys_and_words() {
        let left = Event::TotemPop { left: 2 };
        assert_eq!(left.kind(), Kind::TotemPop);
        assert_eq!(left.body(Format::Json, 1, false)["left"], 2);
        assert_eq!(Event::NoTotems.kind(), Kind::NoTotems);
        let food = Event::NoFood { food: 7 };
        assert!(
            food.body(Format::Discord, 1, false)["content"]
                .as_str()
                .unwrap()
                .contains("out of food")
        );
        let k: Vec<Kind> = serde_json::from_str(r#"["death", "no_totems", "no_food"]"#).unwrap();
        assert_eq!(k, [Kind::Death, Kind::NoTotems, Kind::NoFood]);
    }

    #[test]
    fn the_watch_events_have_names_and_fields() {
        let stalk = Event::Stalk {
            player: "Steve".into(),
            uuid: Uuid::from_u128(1),
            action: "joined",
        };
        assert_eq!(stalk.kind(), Kind::Stalk);
        let v = stalk.body(Format::Json, 5, true);
        assert_eq!(
            (v["event"].as_str(), v["action"].as_str()),
            (Some("stalk"), Some("joined"))
        );
        let q = Event::QueueWarning {
            queue_position: 9,
            threshold: 10,
        };
        assert_eq!(q.kind(), Kind::QueueWarning);
        let v = q.body(Format::Json, 5, false);
        assert_eq!(
            (v["queue_position"].as_u64(), v["threshold"].as_u64()),
            (Some(9), Some(10))
        );
        let s = Event::SessionLimit { minutes_left: 5 };
        assert_eq!(s.kind(), Kind::SessionLimit);
        assert_eq!(s.body(Format::Json, 5, false)["minutes_left"], 5);
        assert!(
            s.body(Format::Discord, 5, false)["content"]
                .as_str()
                .unwrap()
                .contains("5 min")
        );
        let t = Event::Test { bot: "Bot".into() };
        assert_eq!(t.kind(), Kind::Test);
        assert_eq!(t.body(Format::Json, 1, false)["event"], "test");
        // a test goes to one webhook whatever its events
        let mut h = hook("https://x.test/");
        h.events = vec![Kind::Death];
        assert!(!h.wants(Kind::Test));
        assert_eq!(
            Webhooks::default().send_test(0, "Bot".into()),
            Err(SendTestError::NoSuchWebhook)
        );
    }

    #[test]
    fn mention_rejects_overflow_snowflake_and_never_echoes_input() {
        let e = Mention::parse("https://discord.com/api/webhooks/1/topsecret").unwrap_err();
        assert!(!e.contains("topsecret"), "{e}");
        assert!(Mention::parse("99999999999999999999").is_err());
        assert!(Mention::parse("18446744073709551615").is_ok());
        assert!(Mention::parse("18446744073709551616").is_err());
        assert_eq!(discord_content("hello", 0), "…");
    }
}
