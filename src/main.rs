//! A bot that pulls ender pearls out of stasis chambers when their owners
//! ask, so they teleport back. See `README.md` in the repository root.
//!
//! Run with `cargo run --release -- [config.json]`.

mod api;
mod bot_api;
mod chat;
mod config;
mod detect;
mod idle;
mod job;
mod messages;
mod pull;
mod registry;
mod request;
mod server_list;
mod supplies;
#[cfg(test)]
mod tests;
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
use bot_api::{BotApi, held_job};
use config::{AuthMode, Config};
use detect::{Cell, Tracker, find_trapdoor, is_pull_trapdoor, single_owner};
use job::{Home, finish, run_job, settle_home_here, walk_home_stoppable};
use parking_lot::Mutex;
use pull::Outcome;
use registry::{Chamber, LabelError, NEAR_DISTANCE, Registry};
use request::{Command, Hold, Job, Outbox, Queue, Refusal, Replies, request_pull, whitelisted};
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
        self.quick = if stable {
            1
        } else {
            self.quick.saturating_add(1)
        };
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
    base.saturating_mul(2u32.saturating_pow(fails.min(16)))
        .min(max)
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
    /// Names of API users seen in the tab list (lowercase).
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
    /// Each player's last failure, until a pull works.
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
    /// No eating before this.
    next_eat: Option<std::time::Instant>,
    eat_fails: u32,
    /// When the arm last swung (anti-AFK).
    last_swing: Option<std::time::Instant>,
    /// How replies are written (a copy of the config's).
    chat: chat::ChatConfig,
    /// Players whose last command came from public chat (by name).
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

#[derive(Clone, Component, Default)]
struct State {
    cfg: Arc<Config>,
    inner: Arc<Mutex<Inner>>,
    server: Arc<Mutex<pull::ServerView>>,
    /// The attach listener, if `attach` is configured.
    attach: Option<AttachHandle>,
    hooks: Webhooks,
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

async fn wait_tick_until(bot: Client, state: State, done: impl Fn(&Client, &State) -> bool) {
    let mut ticks = bot.get_tick_broadcaster();
    loop {
        if done(&bot, &state) {
            return;
        }
        if let Err(tokio::sync::broadcast::error::RecvError::Closed) = ticks.recv().await {
            return std::future::pending().await;
        }
    }
}

/// Resolves on the first tick a job is waiting in the queue.
async fn job_queued(bot: Client, state: State) {
    wait_tick_until(bot, state, |_, s| !s.inner.lock().queue.is_empty()).await
}

/// Resolves at the first tick a person is attached (never, without attach).
async fn attach_started(bot: Client, state: State) {
    if state.attach.is_none() {
        return std::future::pending().await;
    }
    wait_tick_until(bot, state, attach_active).await
}

/// Resolves when an attach starts or a job queues.
async fn stop_on_attach_or_job(bot: Client, state: State) {
    tokio::select! {
        () = attach_started(bot.clone(), state.clone()) => {}
        () = job_queued(bot, state) => {}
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
    let mut wait = Duration::from_secs(300);
    let account = loop {
        match account(&cfg, flag("--login")).await {
            Ok(account) => break account,
            // exiting would make systemd or the panel sign in again in seconds and keep the
            // limit going; the Microsoft sign-in is already cached, so a retry doesn't ask again
            Err(e) if e.to_string().contains("HTTP 429") => {
                eprintln!(
                    "can't log in as {}: too many sign-ins from this address ({e}); trying again in {} min",
                    cfg.account,
                    wait.as_secs() / 60
                );
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(3600));
            }
            Err(e) => {
                eprintln!("can't log in as {}: {e}", cfg.account);
                std::process::exit(1);
            }
        }
    };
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
            let queue_position = is_server_line(&chat, &text);
            let now = unix_now();
            if let Some(position) = queue_position {
                state
                    .inner
                    .lock()
                    .session
                    .on_text_with(&text, std::time::Instant::now(), position);
            }
            on_chat(&bot, &state, &chat, &text);
            // a server may send huge system messages: keep the start
            text.truncate(text.floor_char_boundary(CHAT_LINE_BYTES));
            let mut inner = state.inner.lock();
            inner.chat_seq += 1;
            let seq = inner.chat_seq;
            inner.chat_log.push_back((seq, now, text));
            if inner.chat_log.len() > CHAT_LOG_LINES {
                inner.chat_log.pop_front();
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether a chat line may tell the queue state (`Position in queue`,
/// `Connected to the server`): only a system line that isn't a player's
/// (`<Name> Position in queue: 1`), since anyone can say it in chat. The
/// action bar and the tab list header have their own path (packets).
fn is_server_line(chat: &ChatPacket, text: &str) -> Option<Option<u32>> {
    let ChatPacket::System(p) = chat else {
        return None;
    };
    if p.overlay {
        return None;
    }
    let position = server_list::queue_position(text);
    if position.is_none() && !text.contains("Connected to the server") {
        return None;
    }
    (chat.split_sender_and_content().0.is_none()).then_some(position)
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
    let new_world = match packet {
        ClientboundGamePacket::Login(_)
        | ClientboundGamePacket::Respawn(_)
        | ClientboundGamePacket::SetTime(_)
        | ClientboundGamePacket::BlockChangedAck(_)
        | ClientboundGamePacket::BlockUpdate(_)
        | ClientboundGamePacket::SectionBlocksUpdate(_)
        | ClientboundGamePacket::RemoveEntities(_) => state.server.lock().on_packet(packet),
        _ => false,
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
                println!(
                    "the pearl of {owner} at {trapdoor} is back (it wasn't used): chamber kept"
                );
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
        let eligible = tick >= inner.world_since + SWEEP_AFTER_WORLD_TICKS;
        let dimension = eligible
            .then(|| bot.world_name().ok().map(|w| w.to_string()))
            .flatten();
        let need_online = dimension.as_deref().is_some_and(|dim| {
            inner.registry.chambers.iter().any(|c| {
                c.removed_at.is_some()
                    && c.dimension
                        .as_deref()
                        .unwrap_or(registry::DEFAULT_DIMENSION)
                        == dim
            })
        });
        let online: HashSet<Uuid> = bot
            .component::<azalea::local_player::TabList>()
            .map(|tab| {
                remember_names(&mut inner.known_names, &state.cfg.api.users, |u| {
                    tab.get(&u).map(|e| e.profile.name.as_str())
                });
                if need_online {
                    tab.keys().copied().collect()
                } else {
                    HashSet::new()
                }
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
            Some(dim) => inner.registry.sweep(tick, &dim, trapdoor_ok, owner_online),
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
    if cfg.auto_kill.enabled && tick.is_multiple_of(4) && idle::attack_nearest(bot, &cfg.auto_kill)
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
    match walk_home_stoppable(&bot, &state, walk).await {
        Home::Failed => println!("couldn't get back home to {home}"),
        Home::Arrived | Home::NewJob | Home::Attached => {}
    }
}

async fn eat(bot: Client, state: State) {
    let _busy = BusyGuard(state.inner.clone());
    // an attach or a pull that comes in ends it
    let stop = stop_on_attach_or_job(bot.clone(), state.clone());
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
    let before = supplies::counts(&bot);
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
    let stop = stop_on_attach_or_job(bot.clone(), state.clone());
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
    mine > 1
        && registry
            .choose(owner, Some(word), from, dimension)
            .is_none()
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
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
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

fn on_chat(bot: &Client, state: &State, chat: &ChatPacket, text: &str) {
    let words = &state.cfg.chat.commands;
    let strict = state.cfg.chat.strict;
    let (name, content, public) = chat::split(chat);
    let Some(name) = name else {
        if matches!(chat, ChatPacket::System(_))
            && unknown_whisper(&content, words)
            && throttled_once("unknown format")
        {
            let start: String = content.chars().take(80).collect();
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
                if !state.cfg.chat.public_commands
                    && request::parse(&content, words, strict).is_some()
                {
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
    if system_public && state.cfg.chat.system_sender(text) != Some(name.as_str()) {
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
            Ok(()) => (
                "labelled",
                messages::fill(&m.labelled, &[("label", &label)]),
            ),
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
                (
                    "forgot",
                    messages::fill(&m.forgot, &[("label", &label), ("pos", &"")]),
                )
            }
            None => ("refused", m.unknown_chamber.clone()),
        },
        Command::Pull(Some(label))
            if state.cfg.chat.unknown_label == chat::UnknownLabel::Refuse
                && inner
                    .registry
                    .choose(uuid, Some(&label), from, dim)
                    .is_none() =>
        {
            ("refused", m.unknown_chamber.clone())
        }
        Command::Pull(label) => {
            let inner = &mut *inner;
            let player = (uuid, name.clone());
            let busy = usize::from(inner.busy);
            // the place in line (a running job counts), and whether it is
            // their own standby or armed pull that was fired
            let placed = if attach_active(bot, state) {
                Err(Refusal::Busy)
            } else if let Some(held) = held_job(inner, uuid, label.as_deref(), (from, dim)) {
                match held {
                    Ok((place, hold)) if hold.fire() => Ok((place, true)),
                    Ok(_) => Err(Refusal::Denied(request::Deny::AlreadyQueued)),
                    Err(refusal) => Err(refusal),
                }
            } else if inner.running() == Some(uuid) {
                Err(Refusal::Denied(request::Deny::AlreadyQueued))
            } else {
                let label = label.as_deref();
                let (registry, queue) = (&inner.registry, &mut inner.queue);
                request_pull(registry, queue, player, label, (from, dim), None)
                    .map(|n| (n + busy, false))
            };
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
                Ok((1, _)) => (
                    "on_my_way",
                    messages::fill(&m.on_my_way, &[("left", &left)]),
                ),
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
        if known
            .iter()
            .any(|(k, v)| *v == u && k.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let key = name.to_ascii_lowercase();
        known.retain(|_, v| *v != u);
        known.insert(key, u);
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

/// How far home may be from the bot's spot, or from a chamber.
const HOME_MAX: i32 = 100;
