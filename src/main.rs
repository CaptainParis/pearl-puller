//! A bot that pulls ender pearls out of stasis chambers when their owners
//! ask, so they teleport back. See `README.md` in this directory.
//!
//! Run with `cargo run --example pearl_puller -- [config.json]`.

mod api;
mod chat;
mod combat;
mod config;
mod detect;
mod idle;
mod messages;
mod pull;
mod registry;
mod request;
mod server_list;
mod supplies;
mod webhook;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use azalea::{
    BlockPos,
    block::properties::Waterlogged,
    client_chat::ChatPacket,
    core::entity_id::MinecraftEntityId,
    prelude::*,
    protocol::packets::game::ClientboundGamePacket,
    registry::builtin::{BlockKind, EntityKind},
};
use azalea_attach::{AttachHandle, Controller};
use combat::{Combat, NoCombat};
use config::{AuthMode, Config};
use detect::{Cell, Tracker, find_trapdoor, is_pull_trapdoor, single_owner};
use parking_lot::Mutex;
use pull::Outcome;
use registry::{Chamber, LabelError, NEAR_DISTANCE, Registry};
use request::{
    Command, Hold, Job, Outbox, Queue, Refusal, Replies, not_attached, request_pull, whitelisted,
};
use serde_json::{Value, json};
use tokio::{sync::oneshot, time::Instant};
use uuid::Uuid;
use webhook::{Event as Hook, Webhooks};

/// The longest one job may take, walking there and back included.
const JOB_DEADLINE: Duration = Duration::from_secs(90);
/// How long an armed pull or standby holds, counted from the request (or
/// from its last extension).
const ARM_WINDOW: Duration = Duration::from_secs(120);
/// Armed pulls and standbys queued or running at once (each can hold the
/// bot for [`ARM_WINDOW`], more when extended).
const MAX_ARMED: usize = 2;
/// Players whose last pull's state is kept for the API.
const MAX_PULL_STATES: usize = 512;
/// No chamber sweep this long (10 s) after a login, respawn or dimension
/// change: the new world's chunks and name are still coming in.
const SWEEP_AFTER_WORLD_TICKS: u64 = 200;

/// The wait before the first reconnect, doubled for each quick disconnect
/// in a row up to [`RECONNECT_MAX`].
const RECONNECT_BASE: Duration = Duration::from_secs(5);
const RECONNECT_MAX: Duration = Duration::from_secs(600);
/// A session this long was a real one: the next wait starts over.
const STABLE_SESSION: Duration = Duration::from_secs(300);

/// How long to wait before rejoining: short at first, longer while the
/// server keeps dropping us (a ban, a full queue, a restart loop).
#[derive(Default)]
struct Backoff {
    /// Disconnects in a row after a session shorter than [`STABLE_SESSION`]
    /// (or no session at all).
    quick: u32,
    logged_in: Option<std::time::Instant>,
}

impl Backoff {
    fn logged_in(&mut self, now: std::time::Instant) {
        self.logged_in = Some(now);
    }

    /// The wait after a disconnect (or a failed connection) at `now`.
    fn down(&mut self, now: std::time::Instant) -> Duration {
        let stable = self
            .logged_in
            .take()
            .is_some_and(|t| now.duration_since(t) >= STABLE_SESSION);
        self.quick = if stable { 1 } else { self.quick.saturating_add(1) };
        let shift = (self.quick - 1).min(16);
        (RECONNECT_BASE * 2u32.pow(shift)).min(RECONNECT_MAX)
    }
}

/// Make azalea's pending rejoin wait `delay` instead of its fixed one.
fn set_reconnect_delay(bot: &Client, delay: Duration) {
    let mut ecs = bot.ecs.write();
    let after = ecs.get_mut::<azalea::auto_reconnect::InternalReconnectAfter>(bot.entity);
    if let Some(mut after) = after {
        after.instant = std::time::Instant::now() + delay;
    }
}

/// Longest wait between restock trips that keep failing or gain nothing.
const RESTOCK_WAIT_MAX: Duration = Duration::from_secs(3600);
/// The wait before eating again after a try that didn't fill the bar, and
/// its cap.
const EAT_WAIT: Duration = Duration::from_secs(10);
const EAT_WAIT_MAX: Duration = Duration::from_secs(300);

/// `base` doubled once per failure in a row, up to `max`.
fn retry_wait(base: Duration, fails: u32, max: Duration) -> Duration {
    base.saturating_mul(2u32.saturating_pow(fails.min(16))).min(max)
}

/// A player's latest pull or arm, for the API. Labels and states only,
/// never coordinates.
#[derive(Clone, Debug)]
struct PullState {
    /// An armed pull's or standby's hold (its kind and end are read live).
    hold: Option<Arc<Hold>>,
    label: Option<String>,
    /// `queued`, `walking`, `ready`, `pulling`, `pulled`, `failed` or
    /// `expired`.
    state: &'static str,
    reason: Option<pull::Reason>,
    updated: u64,
}

impl PullState {
    fn json(&self) -> Value {
        let now = std::time::Instant::now();
        let hold = self.hold.as_ref().map(|h| h.get());
        let kind = match hold {
            None => "pull",
            Some(h) if h.standby => "standby",
            Some(_) => "arm",
        };
        json!({
            "kind": kind,
            "label": self.label,
            "state": self.state,
            "reason": self.reason.map(pull::Reason::key),
            "message": self.reason.map(|r| Outcome::Failed(r).text()),
            "expires_in": hold
                .filter(|_| matches!(self.state, "queued" | "walking" | "ready"))
                .map(|h| h.until.saturating_duration_since(now).as_secs()),
            "updated": self.updated,
        })
    }
}

#[derive(Default)]
struct Inner {
    tick: u64,
    /// The tick our world last changed (login, respawn, dimension change).
    world_since: u64,
    /// Names of API users seen in the tab list (lowercase), so they can log
    /// in by name while offline: a rejoin arms before they are back.
    known_names: HashMap<String, Uuid>,
    tracker: Tracker,
    registry: Registry,
    queue: Queue,
    replies: Replies,
    busy: bool,
    /// The running job (its hold, if it has one, until it ends).
    running_job: Option<Job>,
    home: Option<BlockPos>,
    /// API callers waiting for their job's outcome.
    waiters: HashMap<Uuid, oneshot::Sender<Outcome>>,
    /// Each player's last failure, until a pull works (pruned with
    /// `pull_states`).
    last_failure: HashMap<Uuid, pull::Reason>,
    /// The last job's player, outcome and Unix time (the admin's status).
    last_pull: Option<(String, Outcome, u64)>,
    /// Pulls done and failed since the bot started.
    pulls: (u64, u64),
    /// Unix time of the last login, while connected.
    online_since: Option<u64>,
    api_started: bool,
    /// Whether a person was attached at the last tick (for the log).
    was_attached: bool,
    /// Whispers held while a person is attached.
    outbox: Outbox,
    /// No restock trip before this (an empty barrel isn't visited each tick).
    next_restock: Option<std::time::Instant>,
    /// Restock trips in a row that failed or brought nothing.
    restock_fails: u32,
    /// No eating before this, and the tries in a row that didn't fill the
    /// bar.
    next_eat: Option<std::time::Instant>,
    eat_fails: u32,
    /// When the arm last swung (anti-AFK).
    last_swing: Option<std::time::Instant>,
    /// How replies are written (a copy of the config's).
    chat: chat::ChatConfig,
    /// Players whose last command came from public chat (by name), for
    /// `notify_to: "same"`. At most [`MAX_PULL_STATES`].
    asked_public: HashSet<String>,
    /// Online time and queue, for the attach listener's server list.
    session: server_list::Session,
    /// The last chat lines (line number, unix time, text), for the admin
    /// console.
    chat_log: std::collections::VecDeque<(u64, u64, String)>,
    chat_seq: u64,
    /// The server list icon was asked for (once per process).
    icon_requested: bool,
    /// Each player's latest pull, for the API.
    pull_states: HashMap<Uuid, PullState>,
    backoff: Backoff,
    /// A chambers file write is running.
    saving: bool,
}

/// Tell `player` something they didn't just ask for (pearl saved, pull
/// result), where `chat.notify_to` says.
fn notify(bot: &Client, inner: &mut Inner, attached: bool, player: &str, text: &str) {
    let public = inner
        .chat
        .notify_to
        .public(inner.asked_public.contains(player));
    tell(bot, inner, attached, player, text, public);
}

/// Say `text` in public chat as it is (no `public_format`), with the
/// anti-spam tag if it's on.
fn announce(bot: &Client, inner: &mut Inner, attached: bool, text: &str) {
    let line = inner.chat.announce(text);
    if let Some(msg) = inner.outbox.send(attached, line) {
        bot.chat(msg);
    }
}

/// Answer `player` by whisper or in public chat (as `chat` formats it),
/// now, or after the detach if a person is attached (the bot's own chat
/// doesn't reach the server meanwhile). An empty `text` sends nothing.
fn tell(bot: &Client, inner: &mut Inner, attached: bool, player: &str, text: &str, public: bool) {
    if text.is_empty() {
        return;
    }
    let line = inner.chat.line(player, text, public);
    let dropped = inner.outbox.dropped();
    match inner.outbox.send(attached, line) {
        Some(msg) => bot.chat(msg),
        None if inner.outbox.dropped() > dropped => {
            println!("too many replies held during the attach: dropped one to {player}");
        }
        None => {}
    }
}

impl Inner {
    /// Whose job is running.
    fn running(&self) -> Option<Uuid> {
        self.running_job.as_ref().map(|j| j.uuid)
    }

    /// Remember where `player`'s last command came from (only public counts;
    /// a whisper is the default).
    fn set_asked_public(&mut self, player: &str, public: bool) {
        if !public {
            self.asked_public.remove(player);
            return;
        }
        if self.asked_public.len() >= MAX_PULL_STATES && !self.asked_public.contains(player) {
            let any = self.asked_public.iter().next().cloned();
            any.map(|p| self.asked_public.remove(&p));
        }
        self.asked_public.insert(player.to_owned());
    }

    /// Set a player's pull state (and drop the oldest past the cap).
    fn set_pull(&mut self, player: Uuid, job: Option<&Job>, state: &'static str) {
        let reason = None;
        let updated = unix_now();
        match (self.pull_states.get_mut(&player), job) {
            (Some(p), None) => {
                p.state = state;
                p.updated = updated;
            }
            (_, job) => {
                if !self.pull_states.contains_key(&player)
                    && self.pull_states.len() >= MAX_PULL_STATES
                {
                    let oldest = self
                        .pull_states
                        .iter()
                        .min_by_key(|(_, p)| p.updated)
                        .map(|(u, _)| *u);
                    if let Some(u) = oldest {
                        self.pull_states.remove(&u);
                        self.last_failure.remove(&u);
                    }
                }
                self.pull_states.insert(
                    player,
                    PullState {
                        hold: job.and_then(|j| j.hold.clone()),
                        label: job.and_then(|j| j.label.clone()),
                        state,
                        reason,
                        updated,
                    },
                );
            }
        }
    }

    /// The next job to start: none while one runs or while a person is
    /// attached (the queue keeps its jobs until they detach).
    fn next_job(&mut self, attach_active: bool) -> Option<Job> {
        if self.busy || attach_active {
            return None;
        }
        self.queue.pop()
    }
}

#[derive(Clone, Component)]
struct State {
    cfg: Arc<Config>,
    inner: Arc<Mutex<Inner>>,
    server: Arc<Mutex<pull::ServerView>>,
    /// Plug a combat module in here; the default never interferes.
    combat: Arc<dyn Combat>,
    /// The attach listener, if `attach` is configured.
    attach: Option<AttachHandle>,
    hooks: Webhooks,
}

impl Default for State {
    fn default() -> Self {
        Self {
            cfg: Default::default(),
            inner: Default::default(),
            server: Default::default(),
            combat: Arc::new(NoCombat),
            attach: None,
            hooks: Webhooks::default(),
        }
    }
}

/// A person attached to the bot: its controller isn't the bot (the replay,
/// the handover or the person has its actuators), or a client was admitted
/// and is about to get them.
fn attach_active(bot: &Client, state: &State) -> bool {
    let Some(handle) = &state.attach else {
        return false;
    };
    handle.attached().is_some()
        || bot
            .component::<Controller>()
            .is_ok_and(|c| *c != Controller::Bot)
}

/// Resolves on the first tick a job is waiting in the queue.
async fn job_queued(bot: Client, state: State) {
    let mut ticks = bot.get_tick_broadcaster();
    loop {
        if !state.inner.lock().queue.is_empty() {
            return;
        }
        if let Err(tokio::sync::broadcast::error::RecvError::Closed) = ticks.recv().await {
            return std::future::pending().await;
        }
    }
}

/// Resolves at the first tick a person is attached (never, without attach).
async fn attach_started(bot: Client, state: State) {
    if state.attach.is_none() {
        return std::future::pending().await;
    }
    let mut ticks = bot.get_tick_broadcaster();
    loop {
        if attach_active(&bot, &state) {
            return;
        }
        if let Err(tokio::sync::broadcast::error::RecvError::Closed) = ticks.recv().await {
            return std::future::pending().await;
        }
    }
}

/// Chat lines kept for the admin console, and the most kept of one.
const CHAT_LOG_LINES: usize = 300;
const CHAT_LINE_BYTES: usize = 1024;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The account from the config: offline, or Microsoft with the token cache
/// in `auth_cache` (asking to log in on a web page if it has no token).
/// `force` gets a new Minecraft token even if the cached one is still valid.
async fn account(cfg: &Config, force: bool) -> eyre::Result<Account> {
    Ok(match cfg.auth {
        AuthMode::Offline => Account::offline(&cfg.account),
        AuthMode::Microsoft => {
            // new sign-ins are the Minecraft launcher's (like ZenithProxy's);
            // a bot already signed in keeps the kind it has
            let opts = azalea::account::microsoft::MicrosoftAccountOpts {
                cache_file: Some(cfg.auth_cache.clone()),
                client_id: Some(azalea::auth::sisu::JAVA_CLIENT_ID.to_owned()),
                force_refresh: force,
                ..Default::default()
            };
            Account::microsoft_with_opts(&cfg.account, opts).await?
        }
    })
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> AppExit {
    // pearl_puller [config.json] [--check | --login]
    let (flags, paths): (Vec<String>, Vec<String>) =
        std::env::args().skip(1).partition(|a| a.starts_with("--"));
    let flag = |f: &str| flags.iter().any(|x| x == f);
    if flags.len() > 1 || flags.iter().any(|f| f != "--login" && f != "--check") {
        eprintln!("usage: pearl_puller [config.json] [--check | --login]");
        std::process::exit(2);
    }
    let cfg = Config::load(paths.first().map(String::as_str)).unwrap_or_else(|e| {
        eprintln!("bad config: {e}");
        std::process::exit(1);
    });
    if paths.is_empty() {
        println!(
            "no config file given: running with the defaults (server {}, offline account {})",
            cfg.server, cfg.account
        );
    }
    for w in &cfg.warnings {
        eprintln!("warning: config: {w}");
    }
    let local = cfg.server == "localhost" || cfg.server.starts_with("127.");
    if local && cfg.auth == AuthMode::Offline && !flag("--check") {
        eprintln!(
            "warning: the server is {} and the account is offline: fine for testing, but a \
             real server needs \"server\" (and usually \"auth\": \"microsoft\") in the config",
            cfg.server
        );
    }
    if flag("--check") {
        // the config and the chambers file, nothing else
        if let Err(e) = Registry::load(cfg.chambers_file.clone()) {
            eprintln!("can't read {}: {e}", cfg.chambers_file.display());
            std::process::exit(1);
        }
        println!("config ok");
        std::process::exit(0);
    }
    let account = account(&cfg, flag("--login")).await.unwrap_or_else(|e| {
        eprintln!("can't log in as {}: {e}", cfg.account);
        std::process::exit(1);
    });
    if flag("--login") {
        // only log in (and cache the Microsoft token), then stop
        println!("logged in as {} ({})", account.username(), account.uuid());
        std::process::exit(0);
    }
    let inner = Inner {
        registry: Registry::load(cfg.chambers_file.clone()).unwrap_or_else(|e| {
            eprintln!("can't read {}: {e}", cfg.chambers_file.display());
            std::process::exit(1);
        }),
        queue: Queue::new(cfg.queue_cap),
        replies: Replies::new(Duration::from_secs(cfg.cooldown_s)),
        chat: cfg.chat.clone(),
        ..Default::default()
    };
    println!(
        "{} chambers known; commands by whisper{}; {}",
        inner.registry.chambers.len(),
        if cfg.chat.public_commands {
            format!(" or in public chat (prefix {:?})", cfg.chat.prefix)
        } else {
            " only (public chat off)".to_owned()
        },
        match cfg.whitelist.len() {
            0 => "anyone may pull their own pearls".to_owned(),
            n => format!("only {n} whitelisted players may use the bot"),
        }
    );
    if cfg.chat.public_commands && cfg.chat.prefix.is_empty() {
        eprintln!(
            "warning: chat.public_commands is on with no chat.prefix: any public line that \
             starts with a pull word (like \"home\" or \"tp\") is a command; set chat.prefix \
             (like \"!\")"
        );
    }
    let server = cfg.server.clone();
    let attach = cfg.attach.as_ref().map(config::AttachConfig::plugin);
    let state = State {
        attach: attach.as_ref().map(azalea_attach::AttachPlugin::handle),
        hooks: Webhooks::start(&cfg.webhooks),
        cfg: Arc::new(cfg),
        inner: Arc::new(Mutex::new(inner)),
        server: Default::default(),
        combat: Arc::new(NoCombat),
    };
    if let (Some(handle), Some(cfg)) = (&state.attach, &state.cfg.attach) {
        let offline = server_list::Phase::Offline;
        handle.set_motd(Some(cfg.server_list.motd(
            &offline,
            &state.cfg.account,
            None,
        )));
    }
    let mut builder = ClientBuilder::new().set_handler(handle).set_state(state);
    if let Some(attach) = attach {
        builder = builder.add_plugins(attach);
    }
    builder.start(account, server.as_str()).await
}

async fn handle(bot: Client, event: Event, state: State) -> eyre::Result<()> {
    match event {
        Event::Init => start_api(&bot, &state),
        Event::Login => {
            let mut inner = state.inner.lock();
            inner.online_since = Some(unix_now());
            inner.session.connected(std::time::Instant::now());
            inner.backoff.logged_in(std::time::Instant::now());
            drop(inner);
            state.hooks.send(Hook::Connected {
                bot: bot.username(),
            });
        }
        Event::Spawn => {
            let mut inner = state.inner.lock();
            if !inner.icon_requested {
                inner.icon_requested = true;
                drop(inner);
                request_icon(&bot, &state);
            }
        }
        Event::Disconnect(reason) => {
            state.hooks.send(Hook::Disconnected {
                bot: bot.username(),
                reason: reason.map(|r| r.to_string()),
            });
            state.server.lock().reset();
            let mut inner = state.inner.lock();
            inner.tracker.clear();
            inner.online_since = None;
            inner.session.disconnected();
            update_server_list(&bot, &state, &mut inner);
            let wait = inner.backoff.down(std::time::Instant::now());
            drop(inner);
            println!("disconnected: rejoining in {}s", wait.as_secs());
            set_reconnect_delay(&bot, wait);
        }
        Event::ConnectionFailed(e) => {
            let wait = state.inner.lock().backoff.down(std::time::Instant::now());
            println!("couldn't connect ({e}): retrying in {}s", wait.as_secs());
            set_reconnect_delay(&bot, wait);
        }
        Event::Packet(packet) => on_packet(&bot, &state, &packet),
        Event::Tick => on_tick(&bot, &state),
        Event::Chat(chat) => {
            let mut text = chat.message().to_string();
            let feeds_queue = is_server_line(&chat, &text);
            let mut inner = state.inner.lock();
            if feeds_queue {
                inner.session.on_text(&text, std::time::Instant::now());
            }
            // a server may send huge system messages: keep the start
            text.truncate(text.floor_char_boundary(CHAT_LINE_BYTES));
            inner.chat_seq += 1;
            let seq = inner.chat_seq;
            inner.chat_log.push_back((seq, unix_now(), text));
            if inner.chat_log.len() > CHAT_LOG_LINES {
                inner.chat_log.pop_front();
            }
            drop(inner);
            on_chat(&bot, &state, &chat);
        }
        _ => {}
    }
    Ok(())
}

/// Whether a chat line may tell the queue state (`Position in queue`,
/// `Connected to the server`): only a system line that isn't a player's
/// (`<Name> Position in queue: 1`), since anyone can say it in chat. The
/// action bar and the tab list header have their own path (packets).
fn is_server_line(chat: &ChatPacket, text: &str) -> bool {
    let ChatPacket::System(p) = chat else {
        return false;
    };
    !p.overlay
        && (server_list::queue_position(text).is_some() || text.contains("Connected to the server"))
        && chat.split_sender_and_content().0.is_none()
}

/// The listener's server list text: name, online time, queue (as
/// `attach.server_list` words it).
fn update_server_list(bot: &Client, state: &State, inner: &mut Inner) {
    let (Some(handle), Some(cfg)) = (&state.attach, &state.cfg.attach) else {
        return;
    };
    let phase = inner.session.phase(std::time::Instant::now());
    let pilot = handle.attached().map(|a| a.name);
    let name = bot.username();
    handle.set_motd(Some(cfg.server_list.motd(&phase, &name, pilot.as_deref())));
}

/// Set the listener's icon: the bot's face from its skin (fetched from
/// Mojang's texture server, Steve's without a skin) or a PNG file.
fn request_icon(bot: &Client, state: &State) {
    let (Some(handle), Some(cfg)) = (state.attach.clone(), &state.cfg.attach) else {
        return;
    };
    match cfg.server_list.icon.as_str() {
        "none" => {}
        "head" => {
            let textures = bot.tab_list().ok().and_then(|t| {
                let me = t.get(&bot.uuid())?;
                Some(me.profile.properties.map.get("textures")?.value.clone())
            });
            let url = textures.as_deref().and_then(server_list::skin_url);
            tokio::spawn(async move {
                handle.set_favicon(Some(server_list::head_icon(url).await));
            });
        }
        path => match server_list::icon_from_file(path) {
            Ok(icon) => handle.set_favicon(Some(icon)),
            Err(e) => println!("server list icon: {e}"),
        },
    }
}

/// The UUID of the player with this entity id, if we can see them.
fn player_uuid(bot: &Client, id: i32) -> Option<Uuid> {
    let entity = bot.entity_by_minecraft_id(MinecraftEntityId(id)).ok()??;
    (entity.kind().ok()? == EntityKind::Player).then(|| entity.uuid().ok())?
}

fn on_packet(bot: &Client, state: &State, packet: &ClientboundGamePacket) {
    let hit = matches!(packet, ClientboundGamePacket::DamageEvent(p)
        if bot.entity().minecraft_id().ok() == Some(p.entity_id));
    let new_world = {
        let mut server = state.server.lock();
        server.hit |= hit;
        server.on_packet(packet)
    };
    let text = match packet {
        ClientboundGamePacket::TabList(p) => Some(p.header.to_string()),
        ClientboundGamePacket::SetActionBarText(p) => Some(p.text.to_string()),
        _ => None,
    };
    let pearls = matches!(packet, ClientboundGamePacket::RemoveEntities(_))
        || matches!(packet, ClientboundGamePacket::AddEntity(p)
            if p.entity_type == EntityKind::EnderPearl);
    // most packets need nothing from the bot's state
    if !new_world && !pearls && text.is_none() {
        return;
    }
    let mut inner = state.inner.lock();
    if let Some(text) = text {
        inner.session.on_text(&text, std::time::Instant::now());
    }
    let tick = inner.tick;
    if new_world {
        inner.tracker.clear();
        inner.world_since = tick;
    }
    match packet {
        ClientboundGamePacket::AddEntity(p) if p.entity_type == EntityKind::EnderPearl => {
            if let Some(c) = inner.registry.pearl_back(p.uuid) {
                let (owner, trapdoor) = (c.owner, c.trapdoor);
                println!("the pearl of {owner} at {trapdoor} is back (it wasn't used): chamber kept");
                state.hooks.send(Hook::ChamberAdded {
                    owner,
                    owner_name: pull::name_of(bot, owner),
                    trapdoor,
                });
            }
            let known = inner
                .registry
                .chambers
                .iter()
                .find(|c| c.pearl_uuid == p.uuid)
                .map(|c| c.owner);
            if !inner
                .tracker
                .add(p.id.0, p.uuid, p.data, known, tick, |id| {
                    player_uuid(bot, id)
                })
            {
                println!("tracking too many pearls, ignoring {}", p.uuid);
            }
            inner.registry.pearl_seen(p.uuid);
        }
        ClientboundGamePacket::RemoveEntities(p) => {
            let near = |c: &Chamber| {
                bot.position()
                    .is_ok_and(|me| me.distance_to(c.trapdoor.center()) <= NEAR_DISTANCE)
            };
            for id in &p.entity_ids {
                if let Some(pearl) = inner.tracker.remove(id.0) {
                    inner.registry.pearl_removed(pearl.uuid, tick, near);
                }
            }
        }
        _ => {}
    }
}

fn on_tick(bot: &Client, state: &State) {
    let mut inner = state.inner.lock();
    inner.tick += 1;
    let tick = inner.tick;
    inner
        .tracker
        .resolve_owners(tick, |id| player_uuid(bot, id));
    for (id, pearl_uuid) in inner.tracker.take_settled(tick) {
        settle(bot, state, &mut inner, id, pearl_uuid);
    }
    // written after the lock is let go: the API waits on it meanwhile
    let mut save = None;

    if tick.is_multiple_of(20) {
        // armed pulls and standbys that ran out in line end now, not when
        // the bot gets to them
        let expired = inner.queue.take_expired(std::time::Instant::now());
        if !expired.is_empty() {
            let attached = attach_active(bot, state);
            for job in expired {
                let standby = job.hold.as_ref().is_some_and(|h| h.get().standby);
                let outcome = Outcome::Failed(pull::Reason::ran_out(standby));
                println!("pull for {}: {outcome:?} (queued)", job.player);
                finish(bot, state, &mut inner, attached, &job, outcome);
            }
        }
        update_server_list(bot, state, &mut inner);
        // everything from the bot (its ECS lock) first, the world's lock
        // last: holding the two the other way round can deadlock with the
        // ECS writer that takes the world's lock
        let dimension = bot.world_name().ok().map(|w| w.to_string());
        let online: HashSet<Uuid> = bot
            .component::<azalea::local_player::TabList>()
            .map(|tab| {
                remember_names(&mut inner.known_names, &state.cfg.api.users, |u| {
                    tab.get(&u).map(|e| e.profile.name.as_str())
                });
                tab.keys().copied().collect()
            })
            .unwrap_or_default();
        let owner_online = |u: Uuid| online.contains(&u);
        let world = bot.world().ok();
        // one read lock for the whole sweep, nothing from the bot under it
        let world = world.as_ref().map(|w| w.read());
        let trapdoor_ok = |pos: BlockPos| {
            let state = world.as_ref()?.get_block_state(pos)?;
            Some(is_pull_trapdoor(BlockKind::from(state)))
        };
        let forgotten = match dimension {
            Some(dim) if tick >= inner.world_since + SWEEP_AFTER_WORLD_TICKS => {
                inner.registry.sweep(tick, &dim, trapdoor_ok, owner_online)
            }
            _ => Vec::new(),
        };
        drop(world);
        for c in forgotten {
            println!("forgot chamber at {} (owner {})", c.trapdoor, c.owner);
            let why = if c.removed_at.is_some() {
                // the owner's running pull reports this one itself
                if inner.running() == Some(c.owner) {
                    continue;
                }
                "pearl_gone"
            } else {
                "trapdoor_gone"
            };
            state.hooks.send(Hook::ChamberForgotten {
                owner: c.owner,
                trapdoor: c.trapdoor,
                label: c.label,
                why,
            });
        }
        // one write at a time: a slow one isn't overtaken by the next
        if !inner.saving {
            save = inner.registry.take_save().unwrap_or_else(|e| {
                eprintln!("couldn't save chambers: {e}");
                None
            });
            inner.saving = save.is_some();
        }
    }

    let active = attach_active(bot, state);
    if active != std::mem::replace(&mut inner.was_attached, active) {
        if active {
            println!("a client attached: pulls pause");
            let who = state.attach.as_ref().and_then(AttachHandle::attached);
            state.hooks.send(Hook::Attached {
                player: who.as_ref().map_or_else(String::new, |w| w.name.clone()),
                uuid: who.map_or(Uuid::nil(), |w| w.uuid),
            });
        } else {
            println!("the client detached: pulls resume");
            state.hooks.send(Hook::Detached);
        }
    }
    if let Some(msg) = inner.outbox.release(active, tick) {
        bot.chat(msg);
    }
    if let Some(job) = inner.next_job(active) {
        inner.busy = true;
        inner.running_job = Some(job.clone());
        tokio::spawn(run_job(bot.clone(), state.clone(), job));
    } else if !inner.busy && !active && inner.queue.is_empty() {
        idle_tick(bot, state, &mut inner, tick);
    }
    if state.cfg.auto_totem && !active && tick.is_multiple_of(20) {
        idle::equip_totem(bot);
    }
    drop(inner);
    if let Some(save) = save {
        // the write syncs to disk: not on the event task
        let inner = state.inner.clone();
        tokio::task::spawn_blocking(move || {
            let result = save.write();
            let mut inner = inner.lock();
            inner.saving = false;
            if let Err(e) = result {
                eprintln!("couldn't save chambers: {e}");
                inner.registry.mark_dirty();
            }
        });
    }
}

/// One tick with nothing queued, running or attached: fight, eat, restock,
/// look around, keep from being kicked as AFK.
fn idle_tick(bot: &Client, state: &State, inner: &mut Inner, tick: u64) {
    let cfg = &state.cfg;
    // the nearest-entity search is a full scan: 5 times a second is plenty
    if cfg.auto_kill.enabled
        && tick.is_multiple_of(4)
        && idle::attack_nearest(bot, &cfg.auto_kill)
    {
        return;
    }
    let now = std::time::Instant::now();
    if cfg.anti_afk.enabled
        && inner
            .last_swing
            .is_none_or(|t| now >= t + Duration::from_secs(cfg.anti_afk.every_s))
    {
        inner.last_swing = Some(now);
        idle::swing(bot);
    }
    if cfg.auto_look.enabled && tick.is_multiple_of(10) {
        idle::look_at_player(bot, cfg.auto_look.range);
    }
    // pushed or knocked away from home while idle: walk back (once a minute)
    if tick.is_multiple_of(DRIFT_CHECK_TICKS)
        && let Some(home) = inner.home
        && let Ok(here) = bot.position()
    {
        let away = here.distance_to(home.center());
        if away > cfg.reach && away <= f64::from(HOME_MAX) {
            println!("{away:.0} blocks from home {home}: walking back");
            inner.busy = true;
            tokio::spawn(walk_home_idle(bot.clone(), state.clone(), home));
            return;
        }
    }
    if tick.is_multiple_of(20) {
        let cfg = &state.cfg.supplies;
        let now = std::time::Instant::now();
        if inner.next_eat.is_none_or(|t| now >= t) && supplies::wants_to_eat(bot, cfg) {
            inner.busy = true;
            tokio::spawn(eat(bot.clone(), state.clone()));
        } else if inner.next_restock.is_none_or(|t| now >= t)
            && supplies::wants_restock(bot, cfg, state.cfg.drop_pearls)
        {
            let every = Duration::from_secs(cfg.restock_every_s);
            let wait = retry_wait(every, inner.restock_fails, RESTOCK_WAIT_MAX);
            inner.next_restock = Some(now + wait);
            inner.busy = true;
            tokio::spawn(restock(bot.clone(), state.clone()));
        }
    }
}

/// Ticks between two checks that the idle bot is still at home (1 minute).
const DRIFT_CHECK_TICKS: u64 = 1200;

/// The walk back home after drifting, cut short by an attach or a pull.
async fn walk_home_idle(bot: Client, state: State, home: BlockPos) {
    let _busy = BusyGuard(state.inner.clone());
    let walk = pull::goto_near(&bot, home, 1.5, Instant::now() + JOB_DEADLINE);
    let attached = attach_started(bot.clone(), state.clone());
    let queued = job_queued(bot.clone(), state.clone());
    match walk_home(walk, attached, queued, || bot.stop_pathfinding()).await {
        Home::Failed => println!("couldn't get back home to {home}"),
        Home::Arrived | Home::NewJob | Home::Attached => {}
    }
}

async fn eat(bot: Client, state: State) {
    let _busy = BusyGuard(state.inner.clone());
    // an attach or a pull that comes in ends it
    let stop = async {
        tokio::select! {
            () = attach_started(bot.clone(), state.clone()) => {}
            () = job_queued(bot.clone(), state.clone()) => {}
        }
    };
    let ate = pull::before_attach(supplies::eat(&bot), stop);
    let ate = ate.await;
    let mut inner = state.inner.lock();
    match ate {
        Some(false) => {
            let wait = retry_wait(EAT_WAIT, inner.eat_fails, EAT_WAIT_MAX);
            inner.eat_fails = inner.eat_fails.saturating_add(1);
            inner.next_eat = Some(std::time::Instant::now() + wait);
            println!(
                "tried to eat, but the food bar didn't go up: not again for {}s",
                wait.as_secs()
            );
        }
        Some(true) => {
            inner.eat_fails = 0;
            inner.next_eat = None;
        }
        None => {}
    }
}

/// A trip to the supply barrel and back home, cut short by an attach.
async fn restock(bot: Client, state: State) {
    let _busy = BusyGuard(state.inner.clone());
    let deadline = Instant::now() + JOB_DEADLINE;
    let cfg = &state.cfg;
    let want_pearls = if cfg.drop_pearls > 0 {
        cfg.supplies.keep_pearls
    } else {
        0
    };
    settle_home_here(&bot, &state);
    let before = (supplies::pearls(&bot), supplies::food(&bot));
    // Some(false): failed or nothing gained
    let trip = async {
        let got = supplies::restock(&bot, &cfg.supplies, want_pearls, cfg.reach, deadline).await;
        let gained = match got {
            Ok((pearls, food)) => {
                println!("restocked: {pearls} pearls, {food} food");
                pearls > before.0 || food > before.1
            }
            Err(why) => {
                println!("restock failed: {why}");
                false
            }
        };
        let home = state.inner.lock().home;
        if let Some(home) = home
            && !pull::goto_near(&bot, home, 1.5, deadline).await
        {
            println!("couldn't get back home to {home}");
        }
        gained
    };
    // a person attaching, or a pull asked for, ends the trip
    let stop = async {
        tokio::select! {
            () = attach_started(bot.clone(), state.clone()) => {}
            () = job_queued(bot.clone(), state.clone()) => {}
        }
    };
    let gained = pull::before_attach(trip, stop).await;
    let mut inner = state.inner.lock();
    match gained {
        Some(true) => inner.restock_fails = 0,
        Some(false) => inner.restock_fails = inner.restock_fails.saturating_add(1),
        None => {
            drop(inner);
            bot.stop_pathfinding();
            println!("a client attached or a pull came in: restock stopped");
        }
    }
}

/// A block in a pearl's column that isn't a trapdoor.
fn column_cell(kind: BlockKind) -> Cell {
    match kind {
        BlockKind::Air | BlockKind::CaveAir | BlockKind::VoidAir => Cell::Air,
        BlockKind::Water
        | BlockKind::BubbleColumn
        | BlockKind::Kelp
        | BlockKind::KelpPlant
        | BlockKind::Seagrass
        | BlockKind::TallSeagrass => Cell::Water,
        _ => Cell::Solid,
    }
}

/// A pearl has been around long enough: see if it's parked in a chamber.
fn settle(bot: &Client, state: &State, inner: &mut Inner, id: i32, pearl_uuid: Uuid) {
    let Some(pos) = bot
        .entity_by_uuid(pearl_uuid)
        .and_then(|e| e.position().ok())
    else {
        return;
    };
    let pos = BlockPos::from(pos);
    let Ok(world) = bot.world() else { return };
    let trapdoor = {
        let world = world.read();
        find_trapdoor(pos, |p| {
            world.get_block_state(p).map_or(Cell::Solid, |s| {
                let kind = BlockKind::from(s);
                if is_pull_trapdoor(kind) {
                    let waterlogged = s.property::<Waterlogged>().unwrap_or_default();
                    Cell::Trapdoor { waterlogged }
                } else {
                    column_cell(kind)
                }
            })
        })
    };
    let Some(trapdoor) = trapdoor else { return };
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    let dim = dimension.as_deref();
    inner.tracker.set_trapdoor(id, trapdoor);
    let owners = inner.tracker.owners_at(trapdoor);
    if owners == [detect::Owner::Unknown]
        && let Some(owner) = inner.registry.adopt(trapdoor, dim, pearl_uuid, pos)
    {
        inner.tracker.set_owner(id, owner);
        println!("found the imported pearl of {owner} at {trapdoor}");
        return;
    }
    match single_owner(&owners) {
        Some(owner) if !under_limit(&inner.registry, owner, trapdoor, state.cfg.pearl_limit) => {
            println!("{owner} is at the pearl limit: not saving the pearl at {trapdoor}");
            let name = pull::name_of(bot, owner);
            if let Some(name) = name
                && whitelisted(&state.cfg.whitelist, owner)
            {
                let limit = state.cfg.pearl_limit;
                let text =
                    messages::fill(&state.cfg.chat.messages.limit_reached, &[("limit", &limit)]);
                notify(bot, inner, attach_active(bot, state), &name, &text);
            }
        }
        Some(owner) => {
            let new = inner.registry.upsert(Chamber {
                pos,
                trapdoor,
                owner,
                pearl_uuid,
                label: None,
                seen_at: unix_now(),
                dimension: dimension.clone(),
                removed_at: None,
            });
            if new {
                let owner_name = pull::name_of(bot, owner);
                let allowed = whitelisted(&state.cfg.whitelist, owner);
                println!(
                    "a pearl of {} ({owner}) is saved at {trapdoor}{}",
                    owner_name.as_deref().unwrap_or("?"),
                    if allowed {
                        ""
                    } else {
                        ", but they aren't on the whitelist: no message, and the bot ignores them"
                    }
                );
                if let Some(name) = &owner_name
                    && allowed
                {
                    let message = &state.cfg.chat.messages.saved;
                    notify(bot, inner, attach_active(bot, state), name, message);
                }
                state.hooks.send(Hook::ChamberAdded {
                    owner,
                    owner_name,
                    trapdoor,
                });
            }
        }
        None if keeps_chamber(&inner.registry, trapdoor, dim, &owners) => {
            println!("another pearl landed in the chamber at {trapdoor}: keeping its owner");
        }
        None if owners == [detect::Owner::Unknown] => {
            if throttled_once(&format!("unknown thrower {trapdoor}")) {
                println!(
                    "a pearl at {trapdoor} has no known thrower (thrown before the bot saw \
                     the player, or by someone out of sight): not saved, throw a new one"
                );
            }
        }
        None => {
            if let Some(c) = inner.registry.remove_trapdoor(trapdoor, dim) {
                println!(
                    "chamber at {trapdoor} has pearls with mixed or unknown owners, ignoring it"
                );
                state.hooks.send(Hook::ChamberForgotten {
                    owner: c.owner,
                    trapdoor,
                    label: c.label,
                    why: "mixed_owners",
                });
            }
        }
    }
}

/// Whether a chamber on file at `trapdoor` stays although its pearls have
/// mixed owners: its owner's pearl is still there, so someone else's pearl
/// thrown in doesn't take it away.
fn keeps_chamber(
    registry: &Registry,
    trapdoor: BlockPos,
    dimension: Option<&str>,
    owners: &[detect::Owner],
) -> bool {
    registry
        .chambers
        .iter()
        .find(|c| c.is_at(trapdoor, dimension))
        .is_some_and(|c| owners.contains(&detect::Owner::Known(c.owner)))
}

/// The sender's UUID and tab-list name: the packet's own UUID when it has
/// one (it must be in the tab list), else the exact name. Not ignoring
/// case: a plugin nickname like "bob" must not pass for "Bob".
fn find_sender<'a>(
    sender: Option<Uuid>,
    name: &str,
    mut tab: impl Iterator<Item = (Uuid, &'a str)>,
) -> Option<(Uuid, String)> {
    let found = match sender {
        Some(u) => tab.find(|(t, _)| *t == u),
        None => tab.find(|(_, n)| *n == name),
    };
    found.map(|(u, n)| (u, n.to_owned()))
}

/// A line with no sender we could read that still looks like a whisper
/// with a command word in it: the server may use a whisper format we
/// don't know.
fn unknown_whisper(text: &str, words: &chat::Commands) -> bool {
    // most lines are neither: no copy of the text, nothing long
    if text.len() > CHAT_LINE_BYTES {
        return false;
    }
    // the bot's own whispers, echoed back
    let echo = ["[me ->", "-> ", "You whisper", "To "];
    if echo.iter().any(|e| text.starts_with(e)) {
        return false;
    }
    let marked = text.contains("->")
        || text.contains("From ")
        || text
            .as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"whisper"));
    marked && text.split_whitespace().any(|w| words.word(w).is_some())
}

/// A public `pull <word>` whose word names none of the player's chambers,
/// from a player with more than one: chat, not a command.
fn public_word_is_talk(
    registry: &Registry,
    owner: Uuid,
    word: &str,
    (from, dimension): (BlockPos, Option<&str>),
) -> bool {
    let mine = registry.count_in(owner, dimension);
    mine > 1 && registry.choose(owner, Some(word), from, dimension).is_none()
}

/// Whether a request with `label` means the held job at `held`: no label,
/// or a word that names none of the player's chambers (the hold already
/// picked one), or a label whose chamber is the held one.
fn label_fits_held(
    registry: &Registry,
    player: Uuid,
    label: Option<&str>,
    (from, dimension): (BlockPos, Option<&str>),
    held: BlockPos,
) -> bool {
    label.is_none_or(|l| {
        registry
            .choose(player, Some(l), from, dimension)
            .is_none_or(|c| c.trapdoor == held)
    })
}

/// A chat line the bot sent itself: its UUID, or its own name.
fn is_own_line(sender: Option<Uuid>, name: &str, (uuid, own): (Uuid, &str)) -> bool {
    sender == Some(uuid) || name == own
}

/// Say in the log why a command got no answer (at most once a minute per
/// player), so an admin can see what's wrong without a reply in game.
fn log_ignored(name: &str, why: &str) {
    if throttled_once(name) {
        println!("ignored a command from {name}: {why}");
    }
}

/// True at most once a minute per key (for log lines).
fn throttled_once(key: &str) -> bool {
    static SEEN: std::sync::Mutex<Option<HashMap<String, std::time::Instant>>> =
        std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let seen = seen.get_or_insert_with(HashMap::new);
    let now = std::time::Instant::now();
    if seen
        .get(key)
        .is_some_and(|t| now.duration_since(*t) < Duration::from_secs(60))
    {
        return false;
    }
    if seen.len() > 500 {
        seen.clear();
    }
    seen.insert(key.to_owned(), now);
    true
}

fn on_chat(bot: &Client, state: &State, chat: &ChatPacket) {
    let words = &state.cfg.chat.commands;
    let strict = state.cfg.chat.strict;
    let (name, content, public) = chat::split(chat);
    let (Some(name), content) = (name, content) else {
        let text = chat.content();
        if matches!(chat, ChatPacket::System(_))
            && unknown_whisper(&text, words)
            && throttled_once("unknown format")
        {
            let start: String = text.chars().take(80).collect();
            println!("ignored a whisper in a format I don't know: {start}");
        }
        return;
    };
    // the bot's own lines echoed back: nothing to log or answer
    if is_own_line(chat.sender_uuid(), &name, (bot.uuid(), &bot.username())) {
        return;
    }
    let content = if public {
        match state.cfg.chat.public_command(&content) {
            Some(command) => command.to_owned(),
            None => {
                if !state.cfg.chat.public_commands && request::parse(&content, words, strict).is_some() {
                    log_ignored(
                        &name,
                        "it was said in public chat and public commands are off (chat.public_commands)",
                    );
                }
                return;
            }
        }
    } else {
        content
    };
    let Some(cmd) = request::parse(&content, words, strict) else {
        return;
    };
    // public chat is for pulling: naming and forgetting chambers are
    // whisper commands (a stray "set"/"name" line must not change anything)
    if public && !matches!(cmd, Command::Pull(_)) {
        log_ignored(&name, "label and forget only work by whisper");
        return;
    }
    // in public chat only what the server sends as a player's own chat (with
    // their UUID) counts: system and plugin messages can show any name.
    // Unless public_system_chat is on (2b2t, like Pearl+): then a plain
    // "<Name> text" line counts, the name looked up in the tab list
    let system_public = public && !matches!(chat, ChatPacket::Player(_));
    if system_public
        && state.cfg.chat.system_sender(&chat.message().to_string()) != Some(name.as_str())
    {
        log_ignored(
            &name,
            if state.cfg.chat.public_system_chat {
                "a system message that isn't a plain \"<Name> text\" line"
            } else {
                "the server sent it as a system message, not as the player's own chat \
                 (chat.public_system_chat lets plain <Name> lines count)"
            },
        );
        return;
    }
    // unknown and non-whitelisted senders get no reply at all. A signed
    // message's name may be a display name (a prefix, other case): its UUID
    // says who sent it
    // the tab list is read in place, and the ECS lock let go at once
    let found = bot
        .component::<azalea::local_player::TabList>()
        .ok()
        .and_then(|tab| {
            let entries = tab
                .values()
                .map(|p| (p.profile.uuid, p.profile.name.as_str()));
            find_sender(chat.sender_uuid(), &name, entries)
        });
    let Some((uuid, name)) = found else {
        log_ignored(&name, "not in the tab list");
        return;
    };
    if uuid == bot.uuid() {
        return;
    }
    if public && !system_public && chat.sender_uuid() != Some(uuid) {
        log_ignored(&name, "the message's sender doesn't match the name");
        return;
    }
    if !whitelisted(&state.cfg.whitelist, uuid) {
        log_ignored(&name, "not on the bot's whitelist");
        return;
    }
    let public_reply = state.cfg.chat.reply_to.public(public);
    let m = &state.cfg.chat.messages;

    let from = bot.position().map(BlockPos::from).unwrap_or_default();
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    let dim = dimension.as_deref();
    let mut inner = state.inner.lock();
    // in public chat, someone with no pearls here gets no answer: anyone
    // can say a command word there, and the replies would be spam
    if public && inner.registry.count_in(uuid, dim) == 0 {
        drop(inner);
        log_ignored(&name, "said in public chat, and they have no pearls here");
        return;
    }
    // in public chat, "pull up" or "load it" is talk, not a command: a word
    // that names none of their chambers only pulls when they have just one
    if let Command::Pull(Some(label)) = &cmd
        && public
        && public_word_is_talk(&inner.registry, uuid, label, (from, dim))
    {
        drop(inner);
        log_ignored(
            &name,
            "said in public chat with a word that names none of their chambers, and they have more than one",
        );
        return;
    }
    let now = std::time::Instant::now();
    inner.set_asked_public(&name, public);
    let (kind, answer) = match cmd {
        Command::Label(label) => match inner.registry.set_label(uuid, &label, dim) {
            Ok(()) => ("labelled", messages::fill(&m.labelled, &[("label", &label)])),
            Err(LabelError::Invalid) => ("refused", m.bad_label.clone()),
            Err(LabelError::NoChamber) => ("refused", m.no_chamber.clone()),
        },
        Command::Forget(label) => match inner.registry.forget(uuid, label.as_deref(), from, dim) {
            Some(c) => {
                let label = c.label.clone().unwrap_or_default();
                state.hooks.send(Hook::ChamberForgotten {
                    owner: uuid,
                    trapdoor: c.trapdoor,
                    label: c.label,
                    why: "forget",
                });
                ("forgot", messages::fill(&m.forgot, &[("label", &label), ("pos", &"")]))
            }
            None => ("refused", m.unknown_chamber.clone()),
        },
        Command::Pull(Some(label))
            if state.cfg.chat.unknown_label == chat::UnknownLabel::Refuse
                && inner.registry.choose(uuid, Some(&label), from, dim).is_none() =>
        {
            ("refused", m.unknown_chamber.clone())
        }
        Command::Pull(label) => {
            let inner = &mut *inner;
            let player = (uuid, name.clone());
            let busy = usize::from(inner.busy);
            // the place in line (a running job counts), and whether it is
            // their own standby or armed pull that was fired
            let placed = not_attached(attach_active(bot, state)).and_then(|()| {
                if let Some(held) = held_job(inner, uuid, label.as_deref(), (from, dim)) {
                    let (place, hold) = held?;
                    return if hold.fire() {
                        Ok((place, true))
                    } else {
                        Err(Refusal::Denied(request::Deny::AlreadyQueued))
                    };
                }
                if inner.running() == Some(uuid) {
                    return Err(Refusal::Denied(request::Deny::AlreadyQueued));
                }
                let label = label.as_deref();
                let (registry, queue) = (&inner.registry, &mut inner.queue);
                request_pull(registry, queue, player, label, (from, dim), now, None)
                    .map(|n| (n + busy, false))
            });
            if let Ok((place, false)) = placed {
                let job = inner.queue.last().cloned();
                inner.set_pull(uuid, job.as_ref(), "queued");
                state.hooks.send(Hook::PullQueued {
                    player: name.clone(),
                    uuid,
                    place,
                    via: if public { "public_chat" } else { "whisper" },
                });
            }
            // after this pull: the owner's other chambers here
            let left = inner.registry.count_in(uuid, dim);
            let left = m.left(left.saturating_sub(1));
            match placed {
                Ok((1, _)) => ("on_my_way", messages::fill(&m.on_my_way, &[("left", &left)])),
                Ok((place, _)) => (
                    "queued",
                    messages::fill(&m.queued, &[("place", &place), ("left", &left)]),
                ),
                Err(refusal) => ("refused", m.refusal(&refusal)),
            }
        }
    };
    // one answer of a kind per cooldown, then nothing until it's over (the
    // command itself still works); an empty answer isn't one
    if !answer.is_empty() && inner.replies.reply(uuid, kind, now) {
        tell(
            bot,
            &mut inner,
            attach_active(bot, state),
            &name,
            &answer,
            public_reply,
        );
    }
}

/// Whether `owner` may save a pearl at `trapdoor`: always where they have
/// one already, else only under `limit` chambers (0 is no limit).
fn under_limit(registry: &Registry, owner: Uuid, trapdoor: BlockPos, limit: usize) -> bool {
    let mine = registry.chambers.iter().filter(|c| c.owner == owner);
    limit == 0 || mine.clone().any(|c| c.trapdoor == trapdoor) || mine.count() < limit
}

/// Pulled means the server removed the pearl next to us and its owner
/// stayed online: the chamber is empty. Every other outcome keeps it (an
/// owner who left took the pearl with them; the registry's sweep sees the
/// same thing). A pearl that never showed up can be dropped with `forget`.
/// `dimension` is the bot's (it pulls where it stands): the chamber at the
/// same spot in another world stays.
fn record_outcome(
    registry: &mut Registry,
    trapdoor: BlockPos,
    dimension: Option<&str>,
    outcome: Outcome,
) {
    if outcome == Outcome::Pulled {
        registry.used(trapdoor, dimension);
    }
}

/// Record the current names of the API's users that are in the tab list.
/// Holds one entry per user (a renamed user's old name is dropped).
fn remember_names<'a>(
    known: &mut HashMap<String, Uuid>,
    users: &HashMap<Uuid, String>,
    name_of: impl Fn(Uuid) -> Option<&'a str>,
) {
    for &u in users.keys() {
        let Some(name) = name_of(u) else { continue };
        let key = name.to_ascii_lowercase();
        if known.get(&key) != Some(&u) {
            known.retain(|_, v| *v != u);
            known.insert(key, u);
        }
    }
}

/// Start the HTTP API once, if it's enabled.
fn start_api(bot: &Client, state: &State) {
    let api = &state.cfg.api;
    if !api.enabled || std::mem::replace(&mut state.inner.lock().api_started, true) {
        return;
    }
    let auth = Arc::new(api::Auth {
        users: api.users.clone(),
        admin_password: api.admin_password.clone(),
        peer_password: api.peer_password.clone(),
        whitelist: state.cfg.whitelist.clone(),
        lockout: Default::default(),
        acts: Default::default(),
    });
    let timeouts = Arc::new(api::Timeouts {
        read: Duration::from_secs(10),
        per_job: JOB_DEADLINE + ARM_WINDOW,
    });
    let backend = Arc::new(BotApi {
        bot: bot.clone(),
        state: state.clone(),
    });
    let backend: Arc<dyn api::Backend> = backend;
    let listeners = [
        (api.bind.clone(), api::Listener::Local),
        (api.peer_bind.clone(), api::Listener::Peer),
    ];
    for (bind, listener) in listeners.into_iter().filter(|(b, _)| !b.is_empty()) {
        let (auth, backend, timeouts) = (auth.clone(), backend.clone(), timeouts.clone());
        tokio::spawn(async move {
            // the Tailscale address may come up after the bot starts: retry
            let mut wait = Duration::from_secs(2);
            loop {
                let (a, b, t) = (auth.clone(), backend.clone(), timeouts.clone());
                if let Err(e) = api::serve(&bind, a, b, t, listener).await {
                    eprintln!("the API on {bind}: {e}; retrying in {}s", wait.as_secs());
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
        });
    }
}

/// The API's view of the bot: the same queue and checks as a whisper.
struct BotApi {
    bot: Client,
    state: State,
}

/// `player`'s armed pull or standby that is queued or running and hasn't
/// clicked yet: its place (counting the running job) and hold. `None`: the
/// player holds nothing, go on as usual. A `label` naming another chamber is
/// refused like a second request.
fn held_job(
    inner: &Inner,
    player: Uuid,
    label: Option<&str>,
    at: (BlockPos, Option<&str>),
) -> Option<Result<(usize, Arc<Hold>), Refusal>> {
    let busy = usize::from(inner.busy);
    let (place, job) = match &inner.running_job {
        Some(j) if j.uuid == player => (1, j),
        _ => inner.queue.find(player).map(|(i, j)| (i + busy, j))?,
    };
    let hold = job.hold.clone()?;
    let h = hold.get();
    if h.cancelled || h.clicking {
        return None;
    }
    if !label_fits_held(&inner.registry, player, label, at, job.trapdoor) {
        return Some(Err(Refusal::Denied(request::Deny::AlreadyQueued)));
    }
    Some(Ok((place, hold)))
}

impl BotApi {
    /// A request from a player with a hold (see [`held_job`]): `/arm` and
    /// `/standby` extend it, `/pull` fires it (no cooldown, no "already
    /// queued").
    fn held(
        &self,
        inner: &mut Inner,
        player: Uuid,
        label: Option<&str>,
        kind: api::Kind,
        at: (BlockPos, Option<&str>),
        now: std::time::Instant,
    ) -> Option<Result<api::Queued, Refusal>> {
        let (place, hold) = match held_job(inner, player, label, at)? {
            Ok(held) => held,
            Err(refusal) => return Some(Err(refusal)),
        };
        Some(match kind {
            api::Kind::Arm | api::Kind::Standby => hold
                .extend(now, ARM_WINDOW)
                .map(|()| api::Queued::Extended(ARM_WINDOW.as_secs()))
                .map_err(Refusal::Denied),
            api::Kind::Pull => {
                if waiting(inner, player) || !hold.fire() {
                    return Some(Err(Refusal::Denied(request::Deny::AlreadyQueued)));
                }
                let (tx, rx) = oneshot::channel();
                inner.waiters.insert(player, tx);
                Ok(api::Queued::Fired(place, rx))
            }
        })
    }
}

impl api::Backend for BotApi {
    fn uuid_of(&self, name: &str) -> Option<Uuid> {
        self.bot
            .player_uuid_by_username(name)
            .ok()
            .flatten()
            .or_else(|| {
                let key = name.to_ascii_lowercase();
                self.state.inner.lock().known_names.get(&key).copied()
            })
    }

    fn status(&self, player: Uuid) -> Value {
        let inner = self.state.inner.lock();
        json!({
            "connected": self.bot.logged_in(),
            "attached": attach_active(&self.bot, &self.state),
            "in_queue": inner.queue.contains(player) || inner.running() == Some(player),
            "queue_len": inner.queue.len(),
            "last_failure": inner.last_failure.get(&player).map(|r| r.key()),
            "last_failure_message": inner
                .last_failure
                .get(&player)
                .map(|&r| Outcome::Failed(r).text()),
            "pull": inner.pull_states.get(&player).map(PullState::json),
        })
    }

    /// Labels and age only: a player's coordinates never leave the bot
    /// through a player or peer login.
    fn chambers(&self, player: Uuid) -> Value {
        let inner = self.state.inner.lock();
        let mine: Vec<_> = inner
            .registry
            .chambers
            .iter()
            .filter(|c| c.owner == player)
            .map(|c| json!({"label": c.label, "seen_at": c.seen_at}))
            .collect();
        json!(mine)
    }

    fn info(&self) -> Value {
        let bot = &self.bot;
        let connected = bot.logged_in();
        let inner = self.state.inner.lock();
        json!({
            "bot": connected.then(|| bot.username()),
            "server": self.state.cfg.server,
            "connected": connected,
            "attached": attach_active(bot, &self.state),
            "busy": inner.busy,
            "queue_len": inner.queue.len(),
        })
    }

    fn admin_status(&self) -> Value {
        let bot = &self.bot;
        let connected = bot.logged_in();
        let attached = attach_active(bot, &self.state);
        let mut inner = self.state.inner.lock();
        let server_queue = match inner.session.phase(std::time::Instant::now()) {
            server_list::Phase::Queue {
                position,
                eta,
                queued,
                ..
            } => json!({
                "position": position,
                "eta_s": eta.map(|d| d.as_secs()),
                "queued_s": queued.as_secs(),
            }),
            _ => Value::Null,
        };
        let running = inner
            .running()
            .map(|uuid| pull::name_of(bot, uuid).unwrap_or_else(|| uuid.to_string()));
        let last_pull = inner.last_pull.as_ref().map(|(player, outcome, time)| {
            json!({
                "player": player,
                "result": if *outcome == Outcome::Pulled { "pulled" } else { "failed" },
                "reason": match outcome {
                    Outcome::Pulled => None,
                    Outcome::Failed(r) => Some(r.key()),
                },
                "message": match outcome {
                    Outcome::Pulled => None,
                    Outcome::Failed(_) => Some(outcome.text()),
                },
                "time": time,
            })
        });
        let position = connected
            .then(|| bot.position().ok().map(BlockPos::from))
            .flatten();
        json!({
            "admin": true,
            "connected": connected,
            "online_since": inner.online_since,
            "username": connected.then(|| bot.username()),
            "attached": attached,
            "busy": inner.busy,
            "running": running,
            "queue_len": inner.queue.len(),
            "server_queue": server_queue,
            "queue_server": inner.session.had_queue(),
            "chambers": inner.registry.chambers.len(),
            "pearls": connected.then(|| supplies::pearls(bot)),
            "food": connected.then(|| supplies::food(bot)),
            "health": connected.then(|| bot.health().ok()).flatten(),
            "hunger": connected.then(|| bot.hunger().ok().map(|h| h.food)).flatten(),
            "position": position,
            "home": inner.home,
            "last_pull": last_pull,
            "pulls_done": inner.pulls.0,
            "pulls_failed": inner.pulls.1,
        })
    }

    fn all_chambers(&self) -> Value {
        json!(self.state.inner.lock().registry.chambers)
    }

    fn pull(
        &self,
        player: Uuid,
        name: Option<String>,
        label: Option<String>,
        kind: api::Kind,
    ) -> Result<api::Queued, Refusal> {
        if !self.bot.logged_in() {
            return Err(Refusal::Busy);
        }
        not_attached(attach_active(&self.bot, &self.state))?;
        let from = self.bot.position().map(BlockPos::from).unwrap_or_default();
        let dimension = self.bot.world_name().ok().map(|w| w.to_string());
        let at = (from, dimension.as_deref());
        let now = std::time::Instant::now();
        {
            let mut inner = self.state.inner.lock();
            if let Some(queued) = self.held(&mut inner, player, label.as_deref(), kind, at, now) {
                return queued;
            }
        }
        let held = kind != api::Kind::Pull;
        let online = pull::name_of(&self.bot, player);
        let name = match (online, held) {
            (Some(name), _) => name,
            (None, false) => return Err(Refusal::NotOnline),
            (None, true) => name.unwrap_or_else(|| player.to_string()),
        };
        let mut inner = self.state.inner.lock();
        let inner = &mut *inner;
        if inner.running() == Some(player) || waiting(inner, player) {
            return Err(Refusal::Denied(request::Deny::AlreadyQueued));
        }
        let running_held = inner.running_job.as_ref().is_some_and(|j| j.hold.is_some());
        if held && inner.queue.armed() + usize::from(running_held) >= MAX_ARMED {
            return Err(Refusal::Denied(request::Deny::TooManyArmed));
        }
        let hold = held.then(|| Hold::new(now, ARM_WINDOW, kind == api::Kind::Standby));
        let place = request_pull(
            &inner.registry,
            &mut inner.queue,
            (player, name.clone()),
            label.as_deref(),
            at,
            now,
            hold,
        )?;
        let job = inner.queue.last().cloned();
        inner.set_pull(player, job.as_ref(), "queued");
        let (tx, rx) = oneshot::channel();
        inner.waiters.insert(player, tx);
        let place = place + usize::from(inner.busy);
        self.state.hooks.send(Hook::PullQueued {
            player: name,
            uuid: player,
            place,
            via: "api",
        });
        Ok(api::Queued::New(place, rx))
    }

    fn cancel(&self, player: Uuid) -> bool {
        let mut inner = self.state.inner.lock();
        let inner = &mut *inner;
        let running = inner
            .running_job
            .as_ref()
            .filter(|j| j.uuid == player)
            .and_then(|j| j.hold.clone());
        if let Some(hold) = running {
            // the job sees it on its next tick and ends as cancelled
            return hold.cancel();
        }
        let queued = inner.queue.find(player).and_then(|(_, j)| j.hold.clone());
        if !queued.is_some_and(|h| h.cancel()) {
            return false;
        }
        let Some(job) = inner.queue.remove(player) else {
            return false;
        };
        // never started: report it here as the job would have
        let outcome = Outcome::Failed(pull::Reason::Cancelled);
        println!("pull for {}: {outcome:?} (queued)", job.player);
        inner.set_pull(player, None, "failed");
        if let Some(p) = inner.pull_states.get_mut(&player) {
            p.reason = Some(pull::Reason::Cancelled);
        }
        if let Some(waiter) = inner.waiters.remove(&player) {
            let _ = waiter.send(outcome);
        }
        self.state.hooks.send(Hook::PullFailed {
            player: job.player,
            uuid: player,
            trapdoor: job.trapdoor,
            reason: pull::Reason::Cancelled.key(),
            message: outcome.text(),
        });
        true
    }

    fn detach(&self) -> Option<bool> {
        self.state.attach.as_ref().map(AttachHandle::detach)
    }

    fn chat_log(&self, after: u64) -> Value {
        let inner = self.state.inner.lock();
        let lines: Vec<Value> = inner
            .chat_log
            .iter()
            .filter(|(seq, ..)| *seq > after)
            .map(|(seq, time, text)| json!({"seq": seq, "time": time, "text": text}))
            .collect();
        json!({"lines": lines, "last": inner.chat_seq})
    }

    fn send_chat(&self, text: &str) -> Result<(), &'static str> {
        if !self.bot.logged_in() {
            return Err("the bot isn't online");
        }
        println!("console: {text}");
        self.bot.chat(text);
        Ok(())
    }
}

/// Whether an API caller is still waiting on this player's job. A second
/// request is refused then (409), so the first one keeps its answer.
fn waiting(inner: &Inner, player: Uuid) -> bool {
    inner.waiters.get(&player).is_some_and(|w| !w.is_closed())
}

/// Clears `busy` however the job ends, panics included (an API caller still
/// waiting then gets an error instead of hanging).
struct BusyGuard(Arc<Mutex<Inner>>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.busy = false;
        if let Some(job) = inner.running_job.take() {
            inner.waiters.remove(&job.uuid);
        }
    }
}

async fn run_job(bot: Client, state: State, job: Job) {
    let _busy = BusyGuard(state.inner.clone());
    // the walk there and the clicking; a hold's wait has its own end (the
    // API can extend it), and the clicking after it gets its own time
    let deadline = Instant::now() + JOB_DEADLINE;
    let kind = match job.hold.as_ref().map(|h| h.get().standby) {
        None => "pulling",
        Some(false) => "armed pull",
        Some(true) => "standby",
    };
    println!("{kind} for {} at {}", job.player, job.trapdoor);
    settle_home_here(&bot, &state);
    let phase = |p: pull::Phase| state.inner.lock().set_pull(job.uuid, None, p.key());
    let opts = pull::PullOpts {
        reach: state.cfg.reach,
        max_clicks: state.cfg.max_clicks,
        verify_ticks: state.cfg.verify_ticks,
    };
    let combat = &*state.combat;
    let outcome = pull::unless_attached(
        pull::run(&bot, &job, &opts, combat, &state.server, deadline, &phase),
        attach_started(bot.clone(), state.clone()),
    )
    .await;
    if outcome == Outcome::Failed(pull::Reason::Attached) {
        // the person has the bot now: no walking
        bot.stop_pathfinding();
    }
    println!("pull for {}: {outcome:?}", job.player);
    {
        let attached = attach_active(&bot, &state);
        let mut inner = state.inner.lock();
        finish(&bot, &state, &mut inner, attached, &job, outcome);
        // the job is over for the player (the walk home isn't theirs): a new
        // request may queue, and /status no longer says in_queue
        inner.running_job = None;
    }
    // no pearls to hand over (no supply barrel, or it ran dry): no wait;
    // someone else waiting goes first too: their pull beats a courtesy
    let next_waiting = !state.inner.lock().queue.is_empty();
    if outcome == Outcome::Pulled
        && state.cfg.drop_pearls > 0
        && !next_waiting
        && supplies::pearls(&bot) > 0
    {
        // the owner arrives at the chamber, next to the bot
        let drop = async {
            bot.wait_ticks(20).await;
            supplies::drop_pearls(&bot, job.uuid, state.cfg.drop_pearls).await
        };
        match pull::before_attach(drop, attach_started(bot.clone(), state.clone())).await {
            Some(n) if n < state.cfg.drop_pearls => {
                println!(
                    "out of pearls: dropped {n} of {} for {}",
                    state.cfg.drop_pearls, job.player
                );
            }
            Some(n) => println!("dropped {n} pearls for {}", job.player),
            None => {}
        }
    }
    let (home, more_jobs) = {
        let inner = state.inner.lock();
        (inner.home, !inner.queue.is_empty())
    };
    if let Some(home) = home_to_walk(outcome, home, more_jobs) {
        let walk = pull::goto_near(&bot, home, 1.5, Instant::now() + JOB_DEADLINE);
        let attached = attach_started(bot.clone(), state.clone());
        // a request that comes in on the way starts from here, not from home
        let queued = job_queued(bot.clone(), state.clone());
        match walk_home(walk, attached, queued, || bot.stop_pathfinding()).await {
            Home::Arrived | Home::NewJob => {}
            Home::Failed => println!("couldn't get back home to {home}"),
            Home::Attached => println!("a client attached: not walking home"),
        }
    }
}

/// Report a job's outcome: tell the owner, update the chambers, the
/// webhooks, the API's state and anyone waiting on it.
fn finish(
    bot: &Client,
    state: &State,
    inner: &mut Inner,
    attached: bool,
    job: &Job,
    outcome: Outcome,
) {
    let text = state.cfg.chat.messages.outcome(outcome);
    // an arm made while they were offline has no name yet; a whisper to
    // someone offline goes nowhere; a cancel was their own doing
    if outcome != Outcome::Failed(pull::Reason::Cancelled)
        && let Some(name) = pull::name_of(bot, job.uuid)
    {
        notify(bot, inner, attached, &name, &text);
    }
    let public = &state.cfg.chat.messages.pulled_public;
    if outcome == Outcome::Pulled && !public.is_empty() {
        let text = messages::fill(public, &[("player", &job.player)]);
        let delay = state.cfg.chat.messages.public_after_pull_delay_s;
        if delay > 0.0 {
            let (bot, state, session) = (bot.clone(), state.clone(), inner.online_since);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
                let attached = attach_active(&bot, &state);
                let mut inner = state.inner.lock();
                // a disconnect (or a new login) in between drops the line
                if inner.online_since.is_some() && inner.online_since == session {
                    announce(&bot, &mut inner, attached, &text);
                }
            });
        } else {
            announce(bot, inner, attached, &text);
        }
    }
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    record_outcome(
        &mut inner.registry,
        job.trapdoor,
        dimension.as_deref(),
        outcome,
    );
    state.hooks.send(match outcome {
        Outcome::Pulled => Hook::PullDone {
            player: job.player.clone(),
            uuid: job.uuid,
            trapdoor: job.trapdoor,
        },
        Outcome::Failed(r) => Hook::PullFailed {
            player: job.player.clone(),
            uuid: job.uuid,
            trapdoor: job.trapdoor,
            reason: r.key(),
            message: outcome.text(),
        },
    });
    match outcome {
        Outcome::Pulled => inner.last_failure.remove(&job.uuid),
        Outcome::Failed(r) => inner.last_failure.insert(job.uuid, r),
    };
    inner.last_pull = Some((job.player.clone(), outcome, unix_now()));
    let (done, reason) = match outcome {
        Outcome::Pulled => ("pulled", None),
        Outcome::Failed(r @ (pull::Reason::Expired | pull::Reason::StandbyExpired)) => {
            ("expired", Some(r))
        }
        Outcome::Failed(r) => ("failed", Some(r)),
    };
    inner.set_pull(job.uuid, None, done);
    if let Some(p) = inner.pull_states.get_mut(&job.uuid) {
        p.reason = reason;
    }
    match outcome {
        Outcome::Pulled => inner.pulls.0 += 1,
        Outcome::Failed(_) => inner.pulls.1 += 1,
    }
    if let Some(waiter) = inner.waiters.remove(&job.uuid) {
        let _ = waiter.send(outcome);
    }
}

/// How far home may be from the bot's spot, or from a chamber.
const HOME_MAX: i32 = 100;

fn near_xz(a: BlockPos, b: BlockPos) -> bool {
    (a.x - b.x).abs() <= HOME_MAX && (a.z - b.z).abs() <= HOME_MAX
}

/// Settles home once, the first time the bot goes out on a job or a
/// restock, from where it stands then. Not at spawn: a server with a queue
/// (2b2t) spawns it in the queue first, far from everything. Only once it
/// stands near one of its chambers: the configured home if it's near this
/// spot or a chamber, else this spot (a configured home far from both, like
/// a far base's waypoint or the world spawn, would send it walking off
/// after each pull). Until then there is no walk home.
fn settle_home_here(bot: &Client, state: &State) {
    if state.inner.lock().home.is_some() {
        return;
    }
    let Ok(here) = bot.position() else { return };
    let dim = bot.world_name().ok().map(|w| w.to_string());
    settle_home(&mut state.inner.lock(), state.cfg.home, BlockPos::from(here), dim.as_deref());
}

fn settle_home(
    inner: &mut Inner,
    configured: Option<BlockPos>,
    here: BlockPos,
    dimension: Option<&str>,
) {
    if inner.home.is_some() {
        return;
    }
    let mut traps = inner
        .registry
        .chambers
        .iter()
        .filter(|c| c.in_dimension(dimension))
        .map(|c| c.trapdoor);
    if !traps.clone().any(|t| near_xz(t, here)) {
        return;
    }
    inner.home = Some(match configured {
        Some(home) if near_xz(home, here) || traps.any(|t| near_xz(t, home)) => home,
        Some(home) => {
            println!(
                "home {home} is far from here and from every chamber: home is here, {here}, \
                 instead (fix \"home\" in the config)"
            );
            here
        }
        None => {
            println!("home is here, {here}");
            here
        }
    });
}

/// Where to walk after a job: home, unless more jobs wait or an attach
/// ended the job (the person has, or just had, the bot: no walk is started
/// or re-issued for it).
fn home_to_walk(outcome: Outcome, home: Option<BlockPos>, more_jobs: bool) -> Option<BlockPos> {
    if more_jobs || outcome == Outcome::Failed(pull::Reason::Attached) {
        return None;
    }
    home
}

#[derive(Debug, PartialEq, Eq)]
enum Home {
    Arrived,
    Failed,
    /// A client attached on the way: the walk was dropped and the
    /// pathfinder stopped (so it doesn't walk on under the client, or after
    /// the detach).
    Attached,
    /// A new job came in on the way: the walk was dropped (and the
    /// pathfinder stopped) so the job starts from where the bot is.
    NewJob,
}

/// The walk home, cut by an attach like a job is, and by a new job.
async fn walk_home(
    walk: impl Future<Output = bool>,
    attached: impl Future<Output = ()>,
    queued: impl Future<Output = ()>,
    stop_pathfinding: impl FnOnce(),
) -> Home {
    let home = tokio::select! {
        biased;
        () = attached => Home::Attached,
        () = queued => Home::NewJob,
        arrived = walk => return if arrived { Home::Arrived } else { Home::Failed },
    };
    stop_pathfinding();
    home
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_held_job_is_found_with_its_place_and_fires_once() {
        let me = Uuid::from_u128(1);
        let at = (BlockPos::new(0, 64, 0), None);
        let job = |uuid: Uuid, hold| Job {
            player: "p".into(),
            uuid,
            trapdoor: BlockPos::new(0, 65, 0),
            pearl_uuid: Uuid::nil(),
            label: None,
            hold,
        };
        let mut inner = Inner {
            queue: Queue::new(4),
            ..Default::default()
        };
        assert!(held_job(&inner, me, None, at).is_none(), "holds nothing");
        let hold = Hold::new(std::time::Instant::now(), ARM_WINDOW, true);
        let (queue, other) = (&mut inner.queue, Uuid::from_u128(2));
        queue.push(job(other, None), std::time::Instant::now()).unwrap();
        queue.push(job(me, Some(hold.clone())), std::time::Instant::now()).unwrap();
        // a running job counts in the place, as in the API's and the hook's
        inner.busy = true;
        let (place, h) = held_job(&inner, me, None, at).unwrap().unwrap();
        assert_eq!(place, 3);
        assert!(h.fire() && hold.get().fire);
        assert!(!hold.get().cancelled);
        assert!(held_job(&inner, other, None, at).is_none(), "no hold");
    }

    #[test]
    fn retries_wait_longer_up_to_a_cap() {
        let s = Duration::from_secs;
        assert_eq!(retry_wait(s(60), 0, RESTOCK_WAIT_MAX), s(60));
        assert_eq!(retry_wait(s(60), 2, RESTOCK_WAIT_MAX), s(240));
        assert_eq!(retry_wait(s(60), 30, RESTOCK_WAIT_MAX), RESTOCK_WAIT_MAX);
        assert_eq!(retry_wait(EAT_WAIT, 9, EAT_WAIT_MAX), EAT_WAIT_MAX);
    }

    #[test]
    fn reconnect_waits_double_until_a_session_holds() {
        let t0 = std::time::Instant::now();
        let mut b = Backoff::default();
        let secs = |s: u64| Duration::from_secs(s);
        // connection failures and short sessions: 5, 10, 20 ... capped
        assert_eq!(b.down(t0), secs(5));
        assert_eq!(b.down(t0), secs(10));
        b.logged_in(t0);
        assert_eq!(b.down(t0 + secs(30)), secs(20), "a quick session counts");
        let waits: Vec<_> = (0..10).map(|_| b.down(t0)).collect();
        assert_eq!(waits.last(), Some(&RECONNECT_MAX));
        assert!(waits.windows(2).all(|w| w[0] <= w[1]));
        // a stable session starts over
        b.logged_in(t0);
        assert_eq!(b.down(t0 + STABLE_SESSION), secs(5));
        assert_eq!(b.down(t0 + STABLE_SESSION), secs(10));
    }

    #[test]
    fn a_public_unknown_word_is_talk_with_more_than_one_chamber() {
        let me = Uuid::from_u128(1);
        let chamber = |x: i32, label: Option<&str>| Chamber {
            pos: BlockPos::new(x, 64, 0),
            trapdoor: BlockPos::new(x, 65, 0),
            owner: me,
            pearl_uuid: Uuid::from_u128(x as u128 + 10),
            label: label.map(str::to_owned),
            seen_at: 0,
            dimension: None,
            removed_at: None,
        };
        let from = BlockPos::new(0, 64, 0);
        let mut r = Registry::default();
        assert!(!public_word_is_talk(&r, me, "up", (from, None)), "none: refused as before");
        r.chambers.push(chamber(0, None));
        assert!(!public_word_is_talk(&r, me, "up", (from, None)), "one: pulls it");
        r.chambers.push(chamber(4, Some("base")));
        assert!(public_word_is_talk(&r, me, "up", (from, None)));
        assert!(!public_word_is_talk(&r, me, "Base", (from, None)), "a real label");
        // another player's chambers don't count as theirs
        let mut r = Registry::default();
        r.chambers.push(chamber(0, None));
        let mut other = chamber(8, None);
        other.owner = Uuid::from_u128(2);
        r.chambers.push(other);
        assert!(!public_word_is_talk(&r, me, "up", (from, None)));
    }

    #[test]
    fn a_held_job_takes_no_label_an_unknown_word_or_its_own_label() {
        let me = Uuid::from_u128(1);
        let chamber = |x: i32, label: Option<&str>| Chamber {
            pos: BlockPos::new(x, 64, 0),
            trapdoor: BlockPos::new(x, 65, 0),
            owner: me,
            pearl_uuid: Uuid::from_u128(x as u128 + 10),
            label: label.map(str::to_owned),
            seen_at: 0,
            dimension: None,
            removed_at: None,
        };
        let mut r = Registry::default();
        r.chambers.push(chamber(0, None));
        r.chambers.push(chamber(4, Some("base")));
        // held: the far one; the bot stands by the near one now
        let held = BlockPos::new(4, 65, 0);
        let from = BlockPos::new(0, 64, 0);
        assert!(label_fits_held(&r, me, None, (from, None), held));
        assert!(label_fits_held(&r, me, Some("pls"), (from, None), held), "unknown word");
        assert!(label_fits_held(&r, me, Some("BASE"), (from, None), held));
        r.chambers[0].label = Some("farm".into());
        assert!(!label_fits_held(&r, me, Some("farm"), (from, None), held), "another chamber");
    }

    #[test]
    fn home_settles_near_the_chambers_once() {
        let chamber = |x: i32| Chamber {
            pos: BlockPos::new(x, 64, 0),
            trapdoor: BlockPos::new(x, 64, 0),
            owner: Uuid::nil(),
            pearl_uuid: Uuid::nil(),
            label: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        };
        let queue = BlockPos::new(0, 63, 0);
        let spot = BlockPos::new(1_000_005, 64, 3);
        // no home in the config: not the queue spot, but the spot by the chambers
        let mut inner = Inner::default();
        inner.registry.chambers.push(chamber(1_000_000));
        settle_home(&mut inner, None, queue, None);
        assert_eq!(inner.home, None);
        settle_home(&mut inner, None, spot, None);
        assert_eq!(inner.home, Some(spot));
        settle_home(&mut inner, None, BlockPos::new(1_000_050, 64, 0), None);
        assert_eq!(inner.home, Some(spot), "only once");
        // a configured home far from everything is replaced
        let mut inner = Inner::default();
        let configured = Some(queue);
        inner.registry.chambers.push(chamber(1_000_000));
        settle_home(&mut inner, configured, spot, None);
        assert_eq!(inner.home, Some(spot));
        // a configured home near a chamber stays, wherever the bot is
        let home = BlockPos::new(1_000_002, 64, 0);
        let mut inner = Inner::default();
        let configured = Some(home);
        inner.registry.chambers.push(chamber(1_000_000));
        settle_home(&mut inner, configured, BlockPos::new(1_000_090, 64, 0), None);
        assert_eq!(inner.home, Some(home));
        // a configured home by the bot's spot stays, however far the chambers
        let home = BlockPos::new(1_000_150, 64, 0);
        let mut inner = Inner::default();
        let configured = Some(home);
        inner.registry.chambers.push(chamber(1_000_000));
        settle_home(&mut inner, configured, BlockPos::new(1_000_090, 64, 0), None);
        assert_eq!(inner.home, Some(home));
        // a chamber in another world doesn't make the queue spot home
        let mut inner = Inner::default();
        let mut end = chamber(10);
        end.dimension = Some("minecraft:the_end".into());
        inner.registry.chambers.push(end);
        settle_home(&mut inner, None, queue, Some("minecraft:overworld"));
        assert_eq!(inner.home, None);
        settle_home(&mut inner, None, queue, Some("minecraft:the_end"));
        assert_eq!(inner.home, Some(queue));
        // no chambers yet: nothing to go by, no home
        let mut inner = Inner::default();
        settle_home(&mut inner, None, queue, None);
        assert_eq!(inner.home, None);
    }

    #[test]
    fn a_strangers_pearl_doesnt_drop_your_chamber() {
        let mut registry = Registry::default();
        let td = BlockPos::new(0, 65, 0);
        let (me, stranger) = (Uuid::from_u128(1), Uuid::from_u128(2));
        registry.upsert(Chamber {
            pos: td.down(1),
            trapdoor: td,
            owner: me,
            pearl_uuid: Uuid::from_u128(100),
            label: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        let known = detect::Owner::Known;
        let unknown = detect::Owner::Unknown;
        let both = [known(me), known(stranger)];
        assert!(keeps_chamber(&registry, td, None, &both));
        assert!(keeps_chamber(&registry, td, None, &[unknown, known(me)]));
        // my pearl is gone: nothing to keep
        let not_mine = [known(stranger), unknown];
        assert!(!keeps_chamber(&registry, td, None, &not_mine));
        assert!(!keeps_chamber(&registry, td.up(9), None, &both));
    }

    #[test]
    fn senders_are_found_by_uuid_else_by_name() {
        let (bob, eve) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let tab = [(bob, "Bob"), (eve, "bob_")];
        let find = |sender, name| find_sender(sender, name, tab.iter().copied());
        // a signed message: the UUID wins over a display name
        assert_eq!(find(Some(bob), "[VIP] bob"), Some((bob, "Bob".to_owned())));
        assert_eq!(find(Some(Uuid::from_u128(9)), "Bob"), None);
        // no UUID (a system whisper): the exact name only
        assert_eq!(find(None, "Bob"), Some((bob, "Bob".to_owned())));
        assert_eq!(find(None, "bob_"), Some((eve, "bob_".to_owned())));
        assert_eq!(find(None, "bob"), None, "a nickname differing in case");
        assert_eq!(find(None, "carol"), None);
    }

    #[test]
    fn whisper_like_lines_with_a_command_word_are_flagged() {
        let words = chat::Commands::default();
        assert!(unknown_whisper("Bob -> You: pull", &words));
        assert!(unknown_whisper("Bob whispered to you: load base", &words));
        assert!(unknown_whisper("From Bob: pull", &words));
        assert!(!unknown_whisper("Bob -> You: hello", &words));
        // the bot's own replies echoed back
        assert!(!unknown_whisper("[me -> Bob] pull done", &words));
        assert!(!unknown_whisper("You whisper to Bob: pearl saved", &words));
        assert!(!unknown_whisper("To Bob: pull failed", &words));
        assert!(!unknown_whisper("Restart soon, pull your stuff", &words));
    }

    /// What the bot makes of one chat line, following `on_chat`'s text steps:
    /// who said it, whether it was public, and the command. Lines here are
    /// system text; signed player chat takes the same steps.
    fn heard(cfg: &chat::ChatConfig, line: &str) -> Option<(String, bool, Command)> {
        let packet = ChatPacket::new(line);
        let (name, content, public) = chat::split(&packet);
        let name = name?;
        let content = if public {
            cfg.public_command(&content)?.to_owned()
        } else {
            content
        };
        let cmd = request::parse(&content, &cfg.commands, cfg.strict)?;
        if public {
            if !matches!(cmd, Command::Pull(_)) {
                return None;
            }
            if cfg.system_sender(&packet.message().to_string()) != Some(name.as_str()) {
                return None;
            }
        }
        Some((name, public, cmd))
    }

    fn pull(label: Option<&str>) -> Command {
        Command::Pull(label.map(str::to_owned))
    }

    // The tests below follow ZenithProxy's Pearl+ plugin (LoadInput.parse and
    // its README) input by input. A difference on purpose says so.

    #[test]
    fn pearlplus_whisper_forms_are_understood() {
        let cfg = chat::ChatConfig::default();
        for line in [
            "Bob whispers to you: load",
            "Bob whispers: load",
            "[Bob -> me] load",
            "[[Admin] Bob -> me] load",
            "From Bob: load",
            "From [MVP+] Bob: load",
        ] {
            assert_eq!(heard(&cfg, line), Some(("Bob".into(), false, pull(None))), "{line}");
        }
        assert_eq!(
            heard(&cfg, "Bob whispers to you: load Spawn"),
            Some(("Bob".into(), false, pull(Some("Spawn"))))
        );
        // vanilla-ish and plugin forms
        for line in ["Bob -> me: load", "Bob whispered to you: load"] {
            assert_eq!(heard(&cfg, line), Some(("Bob".into(), false, pull(None))), "{line}");
        }
        // public chat can't spoof them, signed-style or plain
        assert_eq!(heard(&cfg, "<Eve> Bob -> me: load"), None);
    }

    #[test]
    fn pearlplus_keyword_is_case_blind_and_space_blind() {
        let cfg = chat::ChatConfig::default();
        for (text, label) in [
            ("load", None),
            ("LOAD", None),
            ("LoAd", None),
            ("  load  ", None),
            ("load Spawn", Some("Spawn")),
            ("  LoAd   SpAwN  ", Some("SpAwN")),
        ] {
            let line = format!("Bob whispers: {text}");
            assert_eq!(heard(&cfg, &line), Some(("Bob".into(), false, pull(label))), "{text:?}");
        }
    }

    #[test]
    fn pearlplus_command_boundary_is_exact() {
        let cfg = chat::ChatConfig::default();
        for text in ["loader", "loading Spawn", "!load Spawn", "load,", "unload", "reload Spawn", "loa"] {
            assert_eq!(heard(&cfg, &format!("Bob whispers: {text}")), None, "{text}");
        }
    }

    #[test]
    fn pearlplus_trailing_text_is_ignored_unless_strict() {
        // Pearl+ takes "load crew xk3j9" by whisper and in public chat (what
        // players add to get past 2b2t's repeated-message filter). So do we,
        // unless `chat.strict` is on.
        let mut cfg = chat::ChatConfig::default();
        cfg.public_commands = true;
        cfg.public_system_chat = true;
        let lines = [
            "Bob whispers: load Spawn xk3j9",
            "Bob whispers: load Spawn random trailing noise",
            "<Bob> load Spawn xk3j9",
        ];
        for (line, public) in [(lines[0], false), (lines[1], false), (lines[2], true)] {
            assert_eq!(
                heard(&cfg, line),
                Some(("Bob".into(), public, pull(Some("Spawn")))),
                "{line}"
            );
        }
        assert_eq!(
            heard(&cfg, "Bob whispers: load crew ide,ldejnfrkl"),
            Some(("Bob".into(), false, pull(Some("crew"))))
        );
        assert_eq!(heard(&cfg, "Bob whispers: load"), Some(("Bob".into(), false, pull(None))));
        assert_eq!(
            heard(&cfg, "Bob whispers: label a b"),
            Some(("Bob".into(), false, Command::Label("a".into())))
        );
        cfg.strict = true;
        for line in lines {
            assert_eq!(heard(&cfg, line), None, "{line}");
        }
        assert_eq!(heard(&cfg, "Bob whispers: label a b"), None);
    }

    #[test]
    fn pearlplus_public_forms_need_the_switches() {
        let mut cfg = chat::ChatConfig::default();
        // Pearl+ listens to public chat whenever it is on; we need both
        // switches, because plain "<Name>" lines can be faked
        assert_eq!(heard(&cfg, "<Bob> load Spawn"), None, "public_commands off");
        cfg.public_commands = true;
        assert_eq!(heard(&cfg, "<Bob> load Spawn"), None, "public_system_chat off");
        cfg.public_system_chat = true;
        let bob = |label| Some(("Bob".to_owned(), true, pull(label)));
        assert_eq!(heard(&cfg, "<Bob> load"), bob(None));
        assert_eq!(heard(&cfg, "<Bob> load Spawn"), bob(Some("Spawn")));
        assert_eq!(heard(&cfg, "<Bob> LOAD spawn"), bob(Some("spawn")));
        // no prefix needed (Pearl+ 1.1.8 takes none); "!load" is not a command
        // there either, but with chat.prefix "!" it is one here
        assert_eq!(heard(&cfg, "<Bob> !load Spawn"), None);
        cfg.prefix = "!".into();
        assert_eq!(heard(&cfg, "<Bob> !load Spawn"), bob(Some("Spawn")));
        assert_eq!(heard(&cfg, "<Bob> load Spawn"), None, "prefix required once set");
        cfg.prefix.clear();
        // a ranked name counts too, the name after the rank is the sender
        assert_eq!(heard(&cfg, "<[VIP] Bob> load"), bob(None));
        assert_eq!(heard(&cfg, "<[VIP] Bob> load Spawn"), bob(Some("Spawn")));
        assert_eq!(heard(&cfg, "<[VIP] Eve> <Bob> load"), None);
        // someone else's name inside the text can't pass for the sender
        assert_eq!(heard(&cfg, "<Eve> <Bob> load"), None);
    }

    #[test]
    fn pearlplus_has_no_public_label_or_forget_and_no_yes_no() {
        let mut cfg = chat::ChatConfig::default();
        cfg.public_commands = true;
        cfg.public_system_chat = true;
        // label and forget are whisper-only here (Pearl+ has neither)
        assert_eq!(heard(&cfg, "<Bob> label base"), None);
        assert_eq!(heard(&cfg, "<Bob> forget"), None);
        assert!(heard(&cfg, "Bob whispers: label base").is_some());
        assert!(heard(&cfg, "Bob whispers: forget").is_some());
        // Pearl+ asks "do you need a pearl?" and takes yes/no; the bot drops
        // pearls by itself (drop_pearls), so those words are not commands
        for line in ["Bob whispers: yes", "Bob whispers: no", "<Bob> yes"] {
            assert_eq!(heard(&cfg, line), None, "{line}");
        }
    }

    #[test]
    fn pearlplus_keyword_selection_differs_for_an_unknown_word() {
        // Pearl+ refuses a keyword the player wasn't given; here a word that
        // names none of their chambers pulls the nearest one (they can only
        // pull their own), but in public chat with several chambers it is
        // talk, not a command
        let me = Uuid::from_u128(1);
        let chamber = |x: i32, label: Option<&str>| Chamber {
            pos: BlockPos::new(x, 64, 0),
            trapdoor: BlockPos::new(x, 65, 0),
            owner: me,
            pearl_uuid: Uuid::from_u128(100 + x as u128),
            label: label.map(str::to_owned),
            seen_at: x as u64,
            dimension: None,
            removed_at: None,
        };
        let mut r = Registry::default();
        r.chambers = vec![chamber(5, None), chamber(30, Some("Spawn"))];
        let at = (BlockPos::new(0, 64, 0), None);
        let picked = |label| r.choose_to_pull(me, label, at.0, at.1).map(|c| c.trapdoor.x);
        assert_eq!(picked(None), Some(5), "bare load: the nearest");
        assert_eq!(picked(Some("spawn")), Some(30), "keyword is case-blind");
        assert_eq!(picked(Some("Forbidden")), Some(5), "unknown word: the nearest");
        assert!(public_word_is_talk(&r, me, "Forbidden", at));
        assert!(!public_word_is_talk(&r, me, "Spawn", at));
        // chat.unknown_label "refuse": the word must name a chamber
        assert!(r.choose(me, Some("Forbidden"), at.0, at.1).is_none());
        assert_eq!(r.choose(me, Some("spawn"), at.0, at.1).map(|c| c.trapdoor.x), Some(30));
        let c: chat::ChatConfig = serde_json::from_str(r#"{"unknown_label": "refuse"}"#).unwrap();
        assert_eq!(c.unknown_label, chat::UnknownLabel::Refuse);
        assert_eq!(chat::ChatConfig::default().unknown_label, chat::UnknownLabel::Nearest);
        assert!(serde_json::from_str::<chat::ChatConfig>(r#"{"unknown_label": "x"}"#).is_err());
        r.chambers.pop();
        assert!(!public_word_is_talk(&r, me, "Forbidden", at), "one chamber: pulls it");
    }

    #[test]
    fn the_bots_own_lines_are_not_commands_from_others() {
        let me = Uuid::from_u128(7);
        assert!(is_own_line(Some(me), "Anything", (me, "Bot")));
        assert!(is_own_line(None, "Bot", (me, "Bot")));
        assert!(!is_own_line(None, "Bob", (me, "Bot")));
        assert!(!is_own_line(Some(Uuid::from_u128(8)), "Bob", (me, "Bot")));
    }

    #[test]
    fn names_of_api_users_are_remembered_one_each() {
        let alice = Uuid::from_u128(1);
        let users = HashMap::from([(alice, "pw".to_owned())]);
        let mut known = HashMap::new();
        remember_names(&mut known, &users, |u| (u == alice).then_some("Alice"));
        // only users are looked up; a rename replaces the old name
        remember_names(&mut known, &users, |_| Some("Mallory"));
        assert_eq!(known.get("alice"), None, "the newest name wins");
        assert_eq!(known.get("mallory"), Some(&alice));
        remember_names(&mut known, &users, |_| None);
        assert_eq!(known.len(), 1);
    }
    use std::time::Duration;

    use super::*;
    use crate::{combat::Gate, pull::Verify};

    /// A pull whose pearl the server removes while we're next to it; the
    /// owner either stays or logs out within 20 server ticks.
    fn pull_and_record(owner_stays: bool) -> (Outcome, usize) {
        let owner = Uuid::from_u128(1);
        let pearl = Uuid::from_u128(100);
        let trapdoor = BlockPos::new(0, 65, 0);
        let mut registry = Registry::default();
        registry.upsert(Chamber {
            pos: BlockPos::new(0, 64, 0),
            trapdoor,
            owner,
            pearl_uuid: pearl,
            label: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });

        let mut v = Verify::new(1u32, 4, 40);
        v.on_server_time(1000);
        assert_eq!(v.poll(Duration::ZERO, Gate::Go), pull::Step::Click);
        v.clicked(5);
        v.on_ack(6);
        // the server removes the pearl (packet handler and job both see it)
        registry.pearl_removed(pearl, 0, |_| true);
        v.on_pearl_removed();
        let mut outcome = None;
        for (i, t) in (1020..1100).step_by(10).enumerate() {
            v.on_server_time(t);
            v.on_owner_online(owner_stays || i < 1);
            if let pull::Step::Done(o) = v.poll(Duration::from_secs(1), Gate::Go) {
                outcome = Some(o);
                break;
            }
        }
        let outcome = outcome.unwrap();
        record_outcome(&mut registry, trapdoor, None, outcome);
        let overworld = registry::DEFAULT_DIMENSION;
        registry.sweep(100, overworld, |_| Some(true), |_| owner_stays);
        (outcome, registry.chambers.len())
    }

    #[test]
    fn pearl_limit_counts_other_chambers_only() {
        let owner = Uuid::from_u128(1);
        let mut registry = Registry::default();
        for x in 0..2 {
            registry.upsert(Chamber {
                pos: BlockPos::new(x, 64, 0),
                trapdoor: BlockPos::new(x, 65, 0),
                owner,
                pearl_uuid: Uuid::from_u128(100 + x as u128),
                label: None,
                seen_at: 0,
                dimension: None,
                removed_at: None,
            });
        }
        let new = BlockPos::new(9, 65, 0);
        assert!(!under_limit(&registry, owner, new, 2), "a third chamber");
        assert!(
            under_limit(&registry, owner, BlockPos::new(1, 65, 0), 2),
            "a new pearl in one of theirs"
        );
        assert!(under_limit(&registry, owner, new, 3));
        assert!(under_limit(&registry, owner, new, 0), "0 is no limit");
        assert!(
            under_limit(&registry, Uuid::from_u128(2), new, 2),
            "someone else"
        );
    }

    #[test]
    fn removal_with_owner_staying_pulls_and_deletes_the_chamber() {
        assert_eq!(pull_and_record(true), (Outcome::Pulled, 0));
    }

    fn job(n: u128) -> Job {
        Job {
            uuid: Uuid::from_u128(n),
            player: format!("p{n}"),
            trapdoor: BlockPos::new(0, 65, 0),
            pearl_uuid: Uuid::from_u128(100 + n),
            label: None,
            hold: None,
        }
    }

    #[test]
    fn no_job_starts_while_attached_and_the_queue_keeps_them() {
        let mut inner = Inner {
            queue: Queue::new(8),
            ..Default::default()
        };
        inner.queue.push(job(1), std::time::Instant::now()).unwrap();
        assert!(inner.next_job(true).is_none());
        assert_eq!(inner.queue.len(), 1, "kept for after the detach");
        assert_eq!(
            inner.next_job(false).map(|j| j.uuid),
            Some(Uuid::from_u128(1))
        );
        inner.queue.push(job(2), std::time::Instant::now()).unwrap();
        inner.busy = true;
        assert!(inner.next_job(false).is_none());
    }

    #[test]
    fn requests_during_an_attach_are_busy() {
        assert_eq!(not_attached(true), Err(Refusal::Busy));
        assert_eq!(Refusal::Busy.to_string(), "busy");
        assert_eq!(not_attached(false), Ok(()));
    }

    /// A job an attach ended never walks home afterwards: by the time the
    /// walk would start the attach may be over, and the bot would set off
    /// under a person who just detached, or the walk be re-issued after it.
    #[test]
    fn no_walk_home_after_a_job_an_attach_ended() {
        let home = Some(BlockPos::new(5, 64, 5));
        let attached = Outcome::Failed(pull::Reason::Attached);
        assert_eq!(home_to_walk(attached, home, false), None);
        assert_eq!(home_to_walk(Outcome::Pulled, home, false), home);
        assert_eq!(home_to_walk(Outcome::Pulled, home, true), None, "more jobs");
        assert_eq!(home_to_walk(Outcome::Pulled, None, false), None);
    }

    #[tokio::test]
    async fn an_attach_cuts_the_walk_home_and_stops_the_pathfinder() {
        let stopped = std::cell::Cell::new(0);
        let stop = || stopped.set(stopped.get() + 1);
        // attached while walking: the walk is dropped and the pathfinder
        // stopped
        let walking = std::future::pending::<bool>();
        assert_eq!(
            walk_home(walking, std::future::ready(()), std::future::pending(), stop).await,
            Home::Attached
        );
        assert_eq!(stopped.get(), 1);
        // a new job on the way: dropped too, so the job starts from here
        let stop = || stopped.set(stopped.get() + 1);
        assert_eq!(
            walk_home(std::future::pending::<bool>(), std::future::pending(), std::future::ready(()), stop).await,
            Home::NewJob
        );
        assert_eq!(stopped.get(), 2);
        // no attach: the walk's own result, the pathfinder left alone
        let stop = || stopped.set(stopped.get() + 1);
        assert_eq!(
            walk_home(std::future::ready(true), std::future::pending(), std::future::pending(), stop).await,
            Home::Arrived
        );
        let stop = || stopped.set(stopped.get() + 1);
        assert_eq!(
            walk_home(std::future::ready(false), std::future::pending(), std::future::pending(), stop).await,
            Home::Failed
        );
        assert_eq!(stopped.get(), 2);
    }

    #[tokio::test]
    async fn an_attach_ends_a_running_job_as_failed_attached() {
        let never = std::future::pending::<Outcome>();
        let attached = std::future::ready(());
        assert_eq!(
            pull::unless_attached(never, attached).await,
            Outcome::Failed(pull::Reason::Attached)
        );
        assert_eq!(
            Outcome::Failed(pull::Reason::Attached).message(),
            "failed: bot is being controlled"
        );
        // no attach: the job's own outcome
        let done = std::future::ready(Outcome::Pulled);
        assert_eq!(
            pull::unless_attached(done, std::future::pending()).await,
            Outcome::Pulled
        );
    }

    #[test]
    fn removal_then_owner_leaving_fails_and_keeps_the_chamber() {
        assert_eq!(
            pull_and_record(false),
            (Outcome::Failed(pull::Reason::OwnerLeft), 1)
        );
    }
}
