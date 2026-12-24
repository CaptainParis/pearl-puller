use std::future::Future;
use std::time::Duration;

use azalea::{BlockPos, prelude::*};
use tokio::time::Instant;

use super::{
    BusyGuard, HOME_MAX, Inner, JOB_DEADLINE, PULL_LOCKOUT, State, announce, attach_active,
    attach_started, job_queued, record_outcome, tell_prio, unix_now,
};
use crate::config::HomePos;
use crate::pull::Outcome;
use crate::request::Job;
use crate::webhook::{Event as Hook, Webhooks};
use crate::{messages, pull, registry, supplies};

/// Where the bot waits between jobs: a spot in one dimension. It is only
/// walked to from inside that dimension (the same coordinates in another
/// world are somewhere else).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HomeSpot {
    pub(crate) pos: HomePos,
    pub(crate) dimension: String,
}

pub(super) async fn run_job(bot: Client, state: State, job: Job) {
    let _busy = BusyGuard(state.inner.clone());
    // the walk there and the clicking; a hold's wait has its own end (the
    // API can extend it), and the clicking after it gets its own time
    let deadline = Instant::now() + JOB_DEADLINE;
    let kind = match job.hold.as_ref().map(|h| h.get().standby) {
        None => "pulling",
        Some(false) => "armed pull",
        Some(true) => "standby",
    };
    println!(
        "{kind} for {}{} (pearl {})",
        job.player,
        crate::config::at(job.trapdoor),
        job.pearl_uuid
    );
    settle_home_here(&bot, &state);
    let phase = |p: pull::Phase| state.inner.lock().set_pull(job.uuid, None, p.key());
    let cfg = state.cfg();
    let opts = pull::PullOpts {
        reach: cfg.reach,
        max_clicks: cfg.max_clicks,
        verify_ticks: cfg.verify_ticks,
    };
    let outcome = pull::unless_attached(
        pull::run(&bot, &job, &opts, &state.server, deadline, &phase),
        attach_started(bot.clone(), state.clone()),
    )
    .await;
    if outcome == Outcome::Failed(pull::Reason::Attached) {
        // the person has the bot now: no walking
        bot.stop_pathfinding();
    }
    println!("pull for {}: {outcome:?}", job.player);
    if outcome == Outcome::Failed(pull::Reason::PearlMissing) {
        log_missing_pearl(&bot, &job);
    }
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    let arrived = if outcome == Outcome::Pulled {
        arrival_seen(
            pull::before_attach(
                wait_arrival(&bot, job.uuid, job.trapdoor),
                attach_started(bot.clone(), state.clone()),
            )
            .await,
        )
    } else {
        true
    };
    if !arrived {
        println!(
            "{} wasn't seen arriving{}",
            job.player,
            crate::config::at(job.trapdoor)
        );
    }
    let next_waiting = {
        let attached = attach_active(&bot, &state);
        let mut inner = state.inner.lock();
        finish(
            &bot,
            &state,
            &mut inner,
            attached,
            &job,
            (outcome, arrived),
            dimension.as_deref(),
        );
        if outcome == Outcome::Pulled {
            inner.last_done.retain(|_, t| t.elapsed() < PULL_LOCKOUT);
            inner.last_done.insert(job.uuid, std::time::Instant::now());
        }
        // the job is over for the player (the walk home isn't theirs): a new
        // request may queue, and /status no longer says in_queue
        inner.running_job = None;
        !inner.queue.is_empty()
    };
    // no pearls to hand over (no supply barrel, or it ran dry): no wait;
    // someone else waiting goes first too: their pull beats a courtesy
    let drop_n = state.cfg().drop_pearls;
    if outcome == Outcome::Pulled
        && arrived
        && drop_n > 0
        && !next_waiting
        && supplies::pearls(&bot) > 0
    {
        // the owner arrives at the chamber, next to the bot
        let drop = async {
            bot.wait_ticks(20).await;
            // the inventory is open meanwhile: auto-totem keeps off
            let _hands = state.hands.take();
            supplies::drop_pearls(&bot, job.uuid, drop_n).await
        };
        match pull::before_attach(drop, attach_started(bot.clone(), state.clone())).await {
            Some(n) if n < drop_n => {
                println!("out of pearls: dropped {n} of {drop_n} for {}", job.player);
            }
            Some(n) => println!("dropped {n} pearls for {}", job.player),
            None => {}
        }
    }
    let dimension = bot.world_name().ok().map(|w| w.to_string());
    let (home, more_jobs) = {
        let inner = state.inner.lock();
        (inner.home_in(dimension.as_deref()), !inner.queue.is_empty())
    };
    if let Some(home) = home_to_walk(outcome, home, more_jobs) {
        let walk = pull::goto_home(&bot, home, Instant::now() + JOB_DEADLINE);
        match walk_home_stoppable(&bot, &state, walk).await {
            Home::Arrived | Home::NewJob => {}
            Home::Failed => println!("couldn't get back home{}", crate::config::at(home)),
            Home::Attached => println!("a client attached: not walking home"),
        }
    }
}

/// Whether the owner was seen arriving: `None` is a check an attach cut
/// short, which saw nothing.
pub(super) fn arrival_seen(check: Option<bool>) -> bool {
    check.unwrap_or(false)
}

/// How long the owner has to show up at the chamber after their pearl went.
const ARRIVAL_WAIT_TICKS: u32 = 240;

/// Whether the owner shows up near the chamber at `trapdoor` (within 6
/// blocks) within [`ARRIVAL_WAIT_TICKS`]. False at once if the bot goes
/// offline.
async fn wait_arrival(bot: &Client, owner: uuid::Uuid, trapdoor: BlockPos) -> bool {
    let (cx, cy, cz) = (
        f64::from(trapdoor.x) + 0.5,
        f64::from(trapdoor.y),
        f64::from(trapdoor.z) + 0.5,
    );
    for _ in 0..ARRIVAL_WAIT_TICKS {
        // a dead owner (on the respawn screen) is not arriving
        if let Some(p) = bot
            .entity_by_uuid(owner)
            .filter(|e| e.is_alive())
            .and_then(|e| e.position().ok())
            && (p.x - cx).hypot(p.z - cz) <= 6.0
            && (p.y - cy).abs() <= 6.0
        {
            return true;
        }
        if !bot.logged_in() {
            return false;
        }
        bot.wait_ticks(1).await;
    }
    false
}

/// Only a successful pull that was asked for in global chat gets `<player>, pulled`
/// in global chat; every failure, whisper pull, and API pull goes by `/msg`.
pub(super) fn finish_goes_public(job: &Job, outcome: Outcome) -> bool {
    outcome == Outcome::Pulled && job.asked_in_public()
}

/// Report a job's outcome: tell the owner, update the chambers, the
/// webhooks, the API's state and anyone waiting on it.
pub(super) fn finish(
    bot: &Client,
    state: &State,
    inner: &mut Inner,
    attached: bool,
    job: &Job,
    (outcome, arrived): (Outcome, bool),
    dimension: Option<&str>,
) {
    let cfg = state.cfg();
    let public_reply = arrived && finish_goes_public(job, outcome);
    let text = if outcome == Outcome::Pulled && !arrived {
        cfg.chat.messages.pulled_unseen.clone()
    } else if public_reply {
        cfg.chat.messages.pulled.clone()
    } else {
        cfg.chat.messages.outcome_for(outcome, job.label.as_deref())
    };
    // an arm made while they were offline has no name yet; a whisper to
    // someone offline goes nowhere; a cancel was their own doing
    if outcome != Outcome::Failed(pull::Reason::Cancelled)
        && let Some(name) = pull::name_of(bot, job.uuid)
    {
        tell_prio(
            bot,
            inner,
            attached,
            (&name, &text, public_reply),
            crate::request::PRIO_OUTCOME,
        );
    }
    let public = &cfg.chat.messages.pulled_public;
    if outcome == Outcome::Pulled && arrived && !public.is_empty() {
        let player = pull::name_of(bot, job.uuid).unwrap_or_else(|| job.player.clone());
        let text = messages::fill(public, &[("player", &player)]);
        let delay = cfg.chat.messages.public_after_pull_delay_s;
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
    conclude(&state.hooks, inner, job, outcome, dimension);
}

/// The part of [`finish`] that needs nothing from the bot (so it also ends
/// the jobs a disconnect leaves in the queue): update the chambers, the
/// webhooks, the API's state and anyone waiting on the job. `dimension` is
/// the bot's, for a pull that worked.
pub(super) fn conclude(
    hooks: &Webhooks,
    inner: &mut Inner,
    job: &Job,
    outcome: Outcome,
    dimension: Option<&str>,
) {
    record_outcome(&mut inner.registry, job.trapdoor, dimension, outcome);
    hooks.send(match outcome {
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

/// A disconnect ends every plain pull still in the queue as
/// `Failed(Disconnected)`: after the rejoin (minutes later, maybe through a
/// queue) nobody expects it any more, and the bot may come back somewhere
/// else. Armed pulls and standbys stay: waiting out a restart is what they
/// are for, and they run out on their own. The chat lines held for the old
/// connection go too.
pub(super) fn drop_stale_on_disconnect(hooks: &Webhooks, inner: &mut Inner) {
    for job in inner.queue.take_unheld() {
        let outcome = Outcome::Failed(pull::Reason::Disconnected);
        println!("pull for {}: {outcome:?} (queued)", job.player);
        conclude(hooks, inner, &job, outcome, None);
    }
    inner.outbox.clear();
}

fn near_xz(a: BlockPos, b: BlockPos) -> bool {
    a.x.abs_diff(b.x) <= HOME_MAX as u32 && a.z.abs_diff(b.z) <= HOME_MAX as u32
}

/// Settles home once, near chambers, on first job/restock out.
/// Not at spawn: on 2b2t that can be the queue, far from any chamber.
pub(super) fn settle_home_here(bot: &Client, state: &State) {
    if state.inner.lock().home.is_some() {
        return;
    }
    let Ok(here) = bot.position() else { return };
    let dim = bot.world_name().ok().map(|w| w.to_string());
    let cfg = state.cfg();
    let mut inner = state.inner.lock();
    let had = inner.home.is_some();
    settle_home(&mut inner, cfg.home, HomePos::from_vec3(here), dim.as_deref());
    if !had && inner.home.is_some() {
        crate::guest::sync(state, &mut inner, Some(&cfg), &cfg);
    }
}

pub(super) fn settle_home(
    inner: &mut Inner,
    configured: Option<HomePos>,
    here: HomePos,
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
    if !traps.clone().any(|t| near_xz(t, here.block_pos())) {
        return;
    }
    let pos = match configured {
        Some(home)
            if near_xz(home.block_pos(), here.block_pos())
                || traps.any(|t| near_xz(t, home.block_pos())) =>
        {
            home
        }
        Some(home) => {
            println!(
                "home{} is far from here and from every chamber: home is here{} \
                 instead (fix \"home\" in the config)",
                crate::config::at(home),
                crate::config::at(here)
            );
            here
        }
        None => {
            println!("home is here{}", crate::config::at(here));
            here
        }
    };
    inner.home = Some(HomeSpot {
        pos,
        dimension: dimension.unwrap_or(registry::DEFAULT_DIMENSION).to_owned(),
    });
}

/// Where to walk after a job: home, unless more jobs wait or an attach
/// ended the job (the person has, or just had, the bot: no walk is started
/// or re-issued for it).
pub(super) fn home_to_walk(
    outcome: Outcome,
    home: Option<HomePos>,
    more_jobs: bool,
) -> Option<HomePos> {
    if more_jobs || outcome == Outcome::Failed(pull::Reason::Attached) {
        return None;
    }
    home
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Home {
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
pub(super) async fn walk_home(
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

/// [`walk_home`] stopped by an attach or a queued job.
pub(super) async fn walk_home_stoppable(
    bot: &Client,
    state: &State,
    walk: impl Future<Output = bool>,
) -> Home {
    walk_home(
        walk,
        attach_started(bot.clone(), state.clone()),
        job_queued(bot.clone(), state.clone()),
        || bot.stop_pathfinding(),
    )
    .await
}

fn log_missing_pearl(bot: &Client, job: &Job) {
    let trapdoor = job.trapdoor.center();
    let in_index = bot.entity_by_uuid(job.pearl_uuid).is_some();
    let mut ecs = bot.ecs.write();
    let mut query = ecs.query_filtered::<(
        &azalea::entity::Position,
        &azalea::entity::EntityUuid,
        &azalea::core::entity_id::MinecraftEntityId,
    ), azalea::ecs::prelude::With<azalea::entity::metadata::EnderPearl>>();
    let close = query
        .iter(&ecs)
        .filter(|(pos, _, _)| (**pos).distance_to(trapdoor) <= 6.0);
    if !crate::config::log_coords() {
        let count = close.count();
        println!(
            "missing pearl {} (in_index {in_index}, nearby_pearls {count})",
            job.pearl_uuid
        );
        return;
    }
    let nearby: Vec<_> = close
        .map(|(pos, uuid, id)| (**uuid, id.0, BlockPos::from(**pos)))
        .collect();
    drop(ecs);
    let dist_str = bot.position().ok().map_or_else(
        || "?".to_owned(),
        |p| format!("{:.1}", p.distance_to(trapdoor)),
    );
    println!(
        "missing pearl {} at {} (bot dist {}, in_index {}, nearby_pearls {:?})",
        job.pearl_uuid, job.trapdoor, dist_str, in_index, nearby
    );
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::pull::Reason;
    use crate::registry::Chamber;

    fn test_job(uuid: Uuid, trapdoor: BlockPos) -> Job {
        Job {
            player: "Steve".into(),
            uuid,
            trapdoor,
            pearl_uuid: Uuid::from_u128(99),
            label: None,
            hold: None,
            from_public: false,
        }
    }

    fn test_chamber(uuid: Uuid, trapdoor: BlockPos, dim: &str) -> Chamber {
        Chamber {
            pos: trapdoor.down(1),
            trapdoor,
            owner: uuid,
            pearl_uuid: Uuid::from_u128(99),
            label: None,
            owner_name: None,
            seen_at: 0,
            dimension: Some(dim.to_owned()),
            removed_at: None,
        }
    }

    #[test]
    fn conclude_marks_expired_failed_and_pulled() {
        let me = Uuid::from_u128(1);
        let td = BlockPos::new(0, 65, 0);
        let job = test_job(me, td);
        let hooks = Webhooks::default();
        let mut inner = Inner::default();
        inner
            .registry
            .upsert(test_chamber(me, td, "minecraft:overworld"));
        inner
            .registry
            .upsert(test_chamber(me, td, "minecraft:the_nether"));

        for reason in [Reason::Expired, Reason::StandbyExpired] {
            let (tx, rx) = tokio::sync::oneshot::channel();
            inner.waiters.insert(me, tx);
            conclude(&hooks, &mut inner, &job, Outcome::Failed(reason), None);
            assert_eq!(inner.pull_states[&me].state, "expired");
            assert_eq!(inner.pull_states[&me].reason, Some(reason));
            assert_eq!(inner.last_failure.get(&me), Some(&reason));
            assert_eq!(rx.blocking_recv().unwrap(), Outcome::Failed(reason));
        }
        assert_eq!(inner.pulls, (0, 2));
        assert_eq!(inner.registry.chambers.len(), 2);

        let (tx, rx) = tokio::sync::oneshot::channel();
        inner.waiters.insert(me, tx);
        conclude(
            &hooks,
            &mut inner,
            &job,
            Outcome::Pulled,
            Some("minecraft:overworld"),
        );
        assert_eq!(inner.pull_states[&me].state, "pulled");
        assert_eq!(inner.pull_states[&me].reason, None);
        assert!(!inner.last_failure.contains_key(&me));
        assert_eq!(inner.pulls, (1, 2));
        assert_eq!(rx.blocking_recv().unwrap(), Outcome::Pulled);
        assert_eq!(inner.registry.chambers.len(), 1);
        assert_eq!(inner.registry.chambers[0].dimension(), "minecraft:the_nether");
    }

    #[test]
    fn near_xz_boundaries_and_extreme_coords() {
        let origin = BlockPos::new(0, 64, 0);
        assert!(near_xz(origin, BlockPos::new(HOME_MAX, 0, -HOME_MAX)));
        assert!(!near_xz(origin, BlockPos::new(HOME_MAX + 1, 0, 0)));
        assert!(!near_xz(origin, BlockPos::new(0, 0, -(HOME_MAX + 1))));
        assert!(!near_xz(
            BlockPos::new(i32::MIN, 64, 0),
            BlockPos::new(0, 64, 0)
        ));
        assert!(!near_xz(
            BlockPos::new(i32::MIN, 64, i32::MAX),
            BlockPos::new(i32::MAX, 64, i32::MIN)
        ));
    }

    #[test]
    fn home_to_walk_skips_only_when_attached_or_more_jobs() {
        let home = Some(HomePos::from_block(BlockPos::new(1, 64, 1)));
        assert_eq!(
            home_to_walk(Outcome::Failed(Reason::Attached), home, false),
            None
        );
        assert_eq!(home_to_walk(Outcome::Pulled, home, true), None);
        assert_eq!(
            home_to_walk(Outcome::Failed(Reason::Flipped), home, false),
            home
        );
        assert_eq!(
            home_to_walk(Outcome::Failed(Reason::Unreachable), home, false),
            home
        );
        assert_eq!(
            home_to_walk(Outcome::Failed(Reason::Cancelled), home, false),
            home
        );
    }

    #[tokio::test]
    async fn walk_home_prefers_attached_then_new_job() {
        let stopped = std::cell::Cell::new(false);
        let res = walk_home(
            std::future::ready(true),
            std::future::ready(()),
            std::future::ready(()),
            || stopped.set(true),
        )
        .await;
        assert_eq!(res, Home::Attached);
        assert!(stopped.get());

        let stopped = std::cell::Cell::new(false);
        let res = walk_home(
            std::future::ready(true),
            std::future::pending(),
            std::future::ready(()),
            || stopped.set(true),
        )
        .await;
        assert_eq!(res, Home::NewJob);
        assert!(stopped.get());

        let res = walk_home(
            std::future::ready(true),
            std::future::pending(),
            std::future::pending(),
            || {},
        )
        .await;
        assert_eq!(res, Home::Arrived);
    }
}
