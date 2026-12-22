use std::sync::Arc;

use azalea::{BlockPos, prelude::*};
use azalea_attach::AttachHandle;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{ARM_WINDOW, Inner, MAX_ARMED, PullState, State, attach_active, label_fits_held};
use crate::{
    api,
    chat::UnknownLabel,
    pull,
    pull::Outcome,
    request,
    request::{Hold, Refusal, request_pull},
    server_list, supplies,
    webhook::{Event as Hook, Webhooks},
};

/// The API's view of the bot: the same queue and checks as a whisper.
pub(super) struct BotApi {
    pub(super) bot: Client,
    pub(super) state: State,
}

/// `player`'s armed pull or standby that is queued or running and hasn't
/// clicked yet: its place (counting the running job) and hold. `None`: the
/// player holds nothing, go on as usual. A `label` naming another chamber is
/// refused like a second request.
pub(super) fn held_job(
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

/// A request from a player with a hold (see [`held_job`]): `/arm` and
/// `/standby` extend it, `/pull` fires it (no cooldown, no "already
/// queued").
pub(super) fn held(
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
            if waiting(inner, player) || !hold.fire(false) {
                return Some(Err(Refusal::Denied(request::Deny::AlreadyQueued)));
            }
            let (tx, rx) = oneshot::channel();
            inner.waiters.insert(player, tx);
            Ok(api::Queued::Fired(place, rx))
        }
    })
}

/// One `/pull`, `/arm` or `/standby` of the API, with what it read from
/// the bot.
pub(super) struct PullRequest<'a> {
    pub(super) player: Uuid,
    /// The name the API knows the player by, for one who is offline.
    pub(super) name: Option<String>,
    /// Their name in the tab list, if they are online.
    pub(super) online: Option<String>,
    pub(super) label: Option<&'a str>,
    pub(super) kind: api::Kind,
    /// Where the bot is: its position and dimension.
    pub(super) at: (BlockPos, Option<&'a str>),
    pub(super) now: std::time::Instant,
}

/// Queue (or extend, or fire) what `r` asks for. The bot is connected and
/// nobody is attached.
pub(super) fn pull(
    inner: &mut Inner,
    hooks: &Webhooks,
    r: PullRequest<'_>,
) -> Result<api::Queued, Refusal> {
    // the API pulls the chamber it names or none (404): a caller that
    // sends a label never gets another chamber pulled instead, whatever
    // `chat.unknown_label` says about a word in chat
    request::check_label(&inner.registry, r.player, r.label, r.at)?;
    if let Some(queued) = held(inner, r.player, r.label, r.kind, r.at, r.now) {
        return queued;
    }
    let holds = r.kind != api::Kind::Pull;
    let name = match (r.online, holds) {
        (Some(name), _) => name,
        (None, false) => return Err(Refusal::NotOnline),
        (None, true) => r.name.unwrap_or_else(|| r.player.to_string()),
    };
    if inner.running() == Some(r.player) || waiting(inner, r.player) {
        return Err(Refusal::Denied(request::Deny::AlreadyQueued));
    }
    let running_held = inner.running_job.as_ref().is_some_and(|j| j.hold.is_some());
    if holds && inner.queue.armed() + usize::from(running_held) >= MAX_ARMED {
        return Err(Refusal::Denied(request::Deny::TooManyArmed));
    }
    let hold = holds.then(|| Hold::new(r.now, ARM_WINDOW, r.kind == api::Kind::Standby));
    let place = request_pull(
        &inner.registry,
        &mut inner.queue,
        (r.player, name.clone()),
        (r.label, UnknownLabel::Refuse),
        r.at,
        hold,
        false,
    )?;
    let job = inner.queue.last().cloned();
    inner.set_pull(r.player, job.as_ref(), "queued");
    let rx = (r.kind == api::Kind::Pull).then(|| {
        let (tx, rx) = oneshot::channel();
        inner.waiters.insert(r.player, tx);
        rx
    });
    let place = place + usize::from(inner.busy);
    hooks.send(Hook::PullQueued {
        player: name,
        uuid: r.player,
        place,
        via: "api",
    });
    Ok(api::Queued::New(place, rx))
}

/// End `player`'s armed pull or standby. False: nothing to cancel.
pub(super) fn cancel(inner: &mut Inner, hooks: &Webhooks, player: Uuid) -> bool {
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
    crate::job::conclude(hooks, inner, &job, outcome, None);
    true
}

/// A player's `/status`.
pub(super) fn status(inner: &Inner, player: Uuid, connected: bool, attached: bool) -> Value {
    json!({
        "connected": connected,
        "attached": attached,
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

/// What the admin's status reads from the bot itself. All `None` while it
/// is offline.
#[derive(Default)]
pub(super) struct BotView {
    pub(super) connected: bool,
    pub(super) attached: bool,
    pub(super) username: Option<String>,
    pub(super) position: Option<BlockPos>,
    pub(super) pearls: Option<u32>,
    pub(super) food: Option<u32>,
    pub(super) health: Option<f32>,
    pub(super) hunger: Option<u32>,
}

/// The admin's `/status`. `name_of` gives a player's name from the tab
/// list (the running job's owner is shown by name).
pub(super) fn admin_status(
    inner: &mut Inner,
    bot: BotView,
    name_of: impl Fn(Uuid) -> Option<String>,
    now: std::time::Instant,
) -> Value {
    let server_queue = match inner.session.phase(now) {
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
    let base_name = inner.base_name.clone();
    let running = inner
        .running()
        .map(|uuid| name_of(uuid).unwrap_or_else(|| uuid.to_string()));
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
    json!({
        "admin": true,
        "connected": bot.connected,
        "online_since": inner.online_since,
        "username": bot.username,
        "attached": bot.attached,
        "busy": inner.busy,
        "running": running,
        "queue_len": inner.queue.len(),
        "server_queue": server_queue,
        "base_name": base_name,
        "queue_server": inner.session.had_queue(),
        "chambers": inner.registry.chambers.len(),
        "pearls": bot.pearls,
        "food": bot.food,
        "health": bot.health,
        "hunger": bot.hunger,
        "position": bot.position,
        "home": inner.home.as_ref().map(|h| h.pos),
        "home_dimension": inner.home.as_ref().map(|h| h.dimension.as_str()),
        "last_pull": last_pull,
        "pulls_done": inner.pulls.0,
        "pulls_failed": inner.pulls.1,
    })
}

impl BotApi {
    /// What the admin's status shows of the bot itself.
    fn view(&self) -> BotView {
        let bot = &self.bot;
        let attached = attach_active(bot, &self.state);
        if !bot.logged_in() {
            return BotView {
                attached,
                ..BotView::default()
            };
        }
        let (pearls, food) = supplies::counts(bot, &self.state.cfg().supplies);
        BotView {
            connected: true,
            attached,
            username: Some(bot.username()),
            position: bot.position().ok().map(BlockPos::from),
            pearls: Some(pearls),
            food: Some(food),
            health: bot.health().ok(),
            hunger: bot.hunger().ok().map(|h| h.food),
        }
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
        let (connected, attached) = (self.bot.logged_in(), attach_active(&self.bot, &self.state));
        status(&self.state.inner.lock(), player, connected, attached)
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
        let attached = attach_active(bot, &self.state);
        let server = self.state.cfg().server.clone();
        let fallback_name = connected.then(|| bot.username());
        let (username, busy, queue_len) = {
            let inner = self.state.inner.lock();
            (
                connected.then(|| inner.username.clone().or(fallback_name)).flatten(),
                inner.busy,
                inner.queue.len(),
            )
        };
        json!({
            "bot": username,
            "server": server,
            "connected": connected,
            "attached": attached,
            "busy": busy,
            "queue_len": queue_len,
        })
    }

    fn admin_status(&self) -> Value {
        let view = self.view();
        let now = std::time::Instant::now();
        let running_uuid = self.state.inner.lock().running_job.as_ref().map(|j| j.uuid);
        let running_name = running_uuid.and_then(|u| pull::name_of(&self.bot, u));
        let name_of = |uuid| {
            if Some(uuid) == running_uuid {
                running_name.clone()
            } else {
                pull::name_of(&self.bot, uuid)
            }
        };
        admin_status(&mut self.state.inner.lock(), view, name_of, now)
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
        if !self.bot.logged_in() || attach_active(&self.bot, &self.state) {
            return Err(Refusal::Busy);
        }
        let from = self.bot.position().map(BlockPos::from).unwrap_or_default();
        let dimension = self.bot.world_name().ok().map(|w| w.to_string());
        let request = PullRequest {
            player,
            name,
            online: pull::name_of(&self.bot, player),
            label: label.as_deref(),
            kind,
            at: (from, dimension.as_deref()),
            now: std::time::Instant::now(),
        };
        pull(&mut self.state.inner.lock(), &self.state.hooks, request)
    }

    fn cancel(&self, player: Uuid) -> bool {
        cancel(&mut self.state.inner.lock(), &self.state.hooks, player)
    }

    fn detach(&self) -> Option<bool> {
        self.state.attach.as_ref().map(AttachHandle::detach)
    }

    fn connect(&self) -> bool {
        let base = self.state.cfg().auto_reconnect.base();
        let mut inner = self.state.inner.lock();
        if inner.online_since.is_some() || !crate::life::resume_reconnect(&self.bot, base) {
            return false;
        }
        // a stop that was to last (autolog "never") is over
        inner.autolog.pending = None;
        inner.backoff.reset();
        println!("connecting now (asked through the API)");
        true
    }

    fn disconnect(&self) -> bool {
        let mut inner = self.state.inner.lock();
        if inner.online_since.is_none() {
            // offline, waiting to rejoin: stay off until /connect
            let parked = crate::life::cancel_pending_reconnect(&self.bot);
            if parked {
                println!("rejoin cancelled (asked through the API): staying offline");
            }
            return parked;
        }
        let spawn = match &mut inner.autolog.pending {
            None => {
                // like an autolog that never rejoins: only /connect (or a
                // restart) brings the bot back
                inner.autolog.pending = Some(crate::autolog::Plan {
                    message: "asked through the API".to_owned(),
                    wait: None,
                });
                println!("disconnecting (asked through the API): staying offline");
                Some(inner.session_id)
            }
            // an autolog with a wait is under way: the stop is for good now
            Some(plan) if plan.wait.is_some() => {
                plan.wait = None;
                println!("auto disconnect under way: staying offline (asked through the API)");
                None
            }
            Some(_) => None,
        };
        drop(inner);
        if let Some(session_id) = spawn {
            let attached = attach_active(&self.bot, &self.state);
            tokio::spawn(crate::autolog::leave(
                self.bot.clone(),
                self.state.clone(),
                attached,
                session_id,
            ));
        }
        true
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

    /// The console's line goes out through the outbox like every other
    /// line of the bot's: at once if nothing was said in the last second,
    /// else in its turn (or after the detach, while a person is attached).
    fn set_base_name(&self, text: &str) -> Result<Option<String>, api::BaseNameError> {
        let mut inner = self.state.inner.lock();
        crate::set_base_name(&self.state, &mut inner, text)
    }

    fn send_chat(&self, text: &str) -> Result<(), api::ChatError> {
        let prefix = self
            .state
            .cfg()
            .attach
            .as_ref()
            .map_or_else(|| "!".to_owned(), |a| a.chat_prefix.clone());
        if let Some(command) = console_command(text, &prefix) {
            // the console is the operator: answer as an owner, into the log
            // only the word: arguments can hold passwords and webhook URLs
            let word = command.split_whitespace().next().unwrap_or("help");
            println!("console command: {word}");
            let who = crate::pilot::Who {
                uuid: None,
                owner: true,
                spectator: false,
            };
            let mut inner = self.state.inner.lock();
            let lines = crate::pilot::run(&self.bot, &self.state, &mut inner, command, who);
            let now = crate::unix_now();
            for line in lines {
                inner.chat_seq += 1;
                let seq = inner.chat_seq;
                inner.chat_log.push_back((seq, now, strip_codes(&line)));
                if inner.chat_log.len() > crate::CHAT_LOG_LINES {
                    inner.chat_log.pop_front();
                }
            }
            return Ok(());
        }
        if !self.bot.logged_in() {
            return Err(api::ChatError::Offline("the bot isn't online"));
        }
        println!("console: {text}");
        let attached = attach_active(&self.bot, &self.state);
        let out = {
            let mut inner = self.state.inner.lock();
            let tick = inner.tick;
            match inner.outbox.send(attached, tick, text.to_owned()) {
                Some(line) => Some(line),
                None if inner.outbox.new_dropped() => {
                    return Err(api::ChatError::Full("too much chat is waiting to go out"));
                }
                None => None,
            }
        };
        if let Some(line) = out {
            self.bot.chat(line);
        }
        Ok(())
    }
}

/// Whether an API caller is still waiting on this player's job. A second
/// request is refused then (409), so the first one keeps its answer.
fn waiting(inner: &Inner, player: Uuid) -> bool {
    inner.waiters.get(&player).is_some_and(|w| !w.is_closed())
}

/// The bot command in a console line: `/pp status` or `!status` (the
/// attach chat prefix). Anything else is chat for the server.
fn console_command<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    if lower == "/pp" {
        return Some("help");
    }
    if lower.starts_with("/pp ") {
        return Some(text[4..].trim());
    }
    if !prefix.is_empty()
        && let Some(rest) = text.strip_prefix(prefix)
    {
        let rest = rest.trim();
        return Some(if rest.is_empty() { "help" } else { rest });
    }
    None
}

/// A chat line without its color codes.
fn strip_codes(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{a7}' {
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod console_tests {
    use super::{console_command, strip_codes};

    #[test]
    fn console_lines_that_are_bot_commands() {
        assert_eq!(console_command("/pp status", "!"), Some("status"));
        assert_eq!(console_command("/PP name hogwarts", "!"), Some("name hogwarts"));
        assert_eq!(console_command("/pp", "!"), Some("help"));
        assert_eq!(console_command("!name hogwarts", "!"), Some("name hogwarts"));
        assert_eq!(console_command("!", "!"), Some("help"));
        assert_eq!(console_command("hello", "!"), None);
        assert_eq!(console_command("/msg bob hi", "!"), None);
        assert_eq!(console_command("/ppx", "!"), None);
        assert_eq!(console_command("!status", ""), None);
    }

    #[test]
    fn codes_are_stripped() {
        assert_eq!(strip_codes("\u{a7}b[pp] \u{a7}cno"), "[pp] no");
        assert_eq!(strip_codes("abc\u{a7}"), "abc");
        assert_eq!(strip_codes("\u{a7}\u{a7}aok"), "aok");
    }

    #[test]
    fn queued_cancel_records_failure_like_running_cancel() {
        let player = uuid::Uuid::from_u128(1);
        let hooks = crate::webhook::Webhooks::default();
        let mut inner = super::Inner {
            queue: crate::request::Queue::new(4),
            ..Default::default()
        };
        let hold = crate::request::Hold::new(std::time::Instant::now(), crate::ARM_WINDOW, false);
        inner
            .queue
            .push(crate::request::Job {
                player: "Alice".into(),
                uuid: player,
                trapdoor: azalea::BlockPos::new(0, 65, 0),
                pearl_uuid: uuid::Uuid::from_u128(99),
                label: None,
                hold: Some(hold),
                from_public: false,
            })
            .unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel();
        inner.waiters.insert(player, tx);
        assert!(super::cancel(&mut inner, &hooks, player));
        assert_eq!(
            rx.blocking_recv().unwrap(),
            crate::pull::Outcome::Failed(crate::pull::Reason::Cancelled)
        );
        assert_eq!(inner.last_failure.get(&player), Some(&crate::pull::Reason::Cancelled));
        assert_eq!(inner.pulls, (0, 1));
        assert!(inner.last_pull.is_some());
        assert_eq!(inner.pull_states[&player].state, "failed");
        assert_eq!(inner.pull_states[&player].reason, Some(crate::pull::Reason::Cancelled));
    }
}
