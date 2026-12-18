use std::sync::Arc;

use azalea::{BlockPos, prelude::*};
use azalea_attach::AttachHandle;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::{ARM_WINDOW, Inner, MAX_ARMED, PullState, State, attach_active, label_fits_held};
use crate::{
    api, pull,
    pull::Outcome,
    request,
    request::{Hold, Refusal, request_pull},
    server_list, supplies,
    webhook::Event as Hook,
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
        let (pearl_count, food_count) = if connected {
            let c = supplies::counts(bot);
            (Some(c.0), Some(c.1))
        } else {
            (None, None)
        };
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
            "pearls": pearl_count,
            "food": food_count,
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
        if attach_active(&self.bot, &self.state) {
            return Err(Refusal::Busy);
        }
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
