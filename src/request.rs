//! Parsing and authorising pull requests, and the job queue.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use azalea::BlockPos;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::{
    chat::{Commands, UnknownLabel, Word},
    registry::Registry,
};

#[derive(Debug, PartialEq)]
pub enum Command {
    /// `pull [label]`
    Pull(Option<String>),
    /// `label <name>`: name your newest chamber.
    Label(String),
    /// `forget [label]`: drop one of your chambers (e.g. a stale one).
    Forget(Option<String>),
}

/// `strict` false lets a command carry trailing words (`load base xk3j9`,
/// what players add to get past a repeated-message filter): the first is
/// the label, the rest ignored.
pub fn parse(content: &str, words_for: &Commands, strict: bool) -> Option<Command> {
    let mut words = content.split_whitespace();
    let cmd = words_for.word(words.next()?)?;
    let arg = words.next().map(str::to_owned);
    if strict && words.next().is_some() {
        return None;
    }
    match cmd {
        Word::Pull => Some(Command::Pull(arg)),
        Word::Label => arg.map(Command::Label),
        Word::Forget => Some(Command::Forget(arg)),
    }
}

#[derive(Debug, PartialEq)]
pub enum Deny {
    AlreadyQueued,
    QueueFull,
    /// Too many armed pulls waiting (each can hold the bot 2 minutes).
    TooManyArmed,
    /// A hold was extended less than [`HOLD_EXTEND_GAP`] ago.
    TooSoon,
    /// A hold can't be kept past [`HOLD_LIMIT`] after it was made.
    HoldLimit,
}

impl Deny {
    fn row(&self) -> (&'static str, &'static str, u16) {
        match self {
            Deny::AlreadyQueued => ("already_queued", "already queued", 409),
            Deny::QueueFull => ("queue_full", "queue full, try later", 503),
            Deny::TooManyArmed => ("too_many_holds", "too many holds waiting, try later", 503),
            Deny::TooSoon => ("too_soon", "too soon", 429),
            Deny::HoldLimit => ("hold_limit", "hold limit", 409),
        }
    }
}

impl fmt::Display for Deny {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.row().1)
    }
}

/// Why a pull request (whisper or API) wasn't queued.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    NotOnline,
    /// The player has no chamber here at all.
    NoChamber,
    /// The player's chambers are all in another world than the bot's.
    OtherWorld,
    /// The bot is too far from the chamber to walk there in time.
    Away,
    Denied(Deny),
    /// A person is attached to the bot: no pulls until they detach.
    Busy,
}

impl Refusal {
    fn row(&self) -> (&'static str, &'static str, u16) {
        match self {
            Refusal::NotOnline => ("not_online", "you must be online", 409),
            Refusal::NoChamber => ("no_chamber", "you own no pearl here", 404),
            Refusal::OtherWorld => ("other_world", "your pearls are in another world", 404),
            Refusal::Away => ("away", "the bot is away from the chambers", 503),
            Refusal::Denied(deny) => deny.row(),
            Refusal::Busy => ("busy", "busy", 503),
        }
    }

    /// Stable name for the API.
    pub fn key(&self) -> &'static str {
        self.row().0
    }

    /// The HTTP status the API answers with.
    pub fn status(&self) -> u16 {
        self.row().2
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(self.row().1)
    }
}

/// Why `player` has nothing to pull in `dimension`: their chambers are all
/// in another world, or they have none (or none by that name) here.
fn nothing_here(registry: &Registry, player: Uuid, dimension: Option<&str>) -> Refusal {
    if registry.count_in(player, dimension) == 0 && registry.owns_any(player) {
        Refusal::OtherWorld
    } else {
        Refusal::NoChamber
    }
}

/// A `label` must name one of `player`'s chambers in `dimension`: the HTTP
/// API never falls back to another chamber than the one asked for.
pub fn check_label(
    registry: &Registry,
    player: Uuid,
    label: Option<&str>,
    (from, dimension): (BlockPos, Option<&str>),
) -> Result<(), Refusal> {
    let missing = label.is_some() && registry.choose(player, label, from, dimension).is_none();
    if missing {
        return Err(nothing_here(registry, player, dimension));
    }
    Ok(())
}

/// Queue a pull of `player`'s chamber (the one `pull [label]` picks). The
/// one path for whispers and the API. With [`UnknownLabel::Nearest`] a
/// label that names none of their chambers pulls the nearest; with
/// [`UnknownLabel::Refuse`] it is refused. Returns the queue position.
pub fn request_pull(
    registry: &Registry,
    queue: &mut Queue,
    (player, name): (Uuid, String),
    (label, unknown): (Option<&str>, UnknownLabel),
    (from, dimension): (BlockPos, Option<&str>),
    hold: Option<Arc<Hold>>,
    from_public: bool,
) -> Result<usize, Refusal> {
    // the bot pulls where it stands: chambers elsewhere can't be reached
    let chosen = match unknown {
        UnknownLabel::Nearest => registry.choose_to_pull(player, label, from, dimension),
        UnknownLabel::Refuse => registry.choose(player, label, from, dimension),
    };
    let c = chosen.ok_or_else(|| nothing_here(registry, player, dimension))?;
    if too_far(from, c.trapdoor) {
        return Err(Refusal::Away);
    }
    let job = Job {
        player: name,
        uuid: player,
        trapdoor: c.trapdoor,
        pearl_uuid: c.pearl_uuid,
        label: c.label.clone(),
        hold,
        from_public,
    };
    queue.push(job).map_err(Refusal::Denied)
}

/// The farthest (in blocks, level) the bot is from a chamber it is asked to
/// pull: a job has 90 s to walk there.
pub const MAX_PULL_DISTANCE: i32 = 300;

fn too_far(from: BlockPos, trapdoor: BlockPos) -> bool {
    let dx = i64::from(from.x) - i64::from(trapdoor.x);
    let dz = i64::from(from.z) - i64::from(trapdoor.z);
    let lim = i64::from(MAX_PULL_DISTANCE);
    dx.abs() > lim || dz.abs() > lim || dx * dx + dz * dz > lim * lim
}

#[derive(Clone, Debug, PartialEq)]
pub struct Job {
    pub player: String,
    pub uuid: Uuid,
    pub trapdoor: BlockPos,
    pub pearl_uuid: Uuid,
    pub label: Option<String>,
    /// An armed pull or a standby: it may start with the owner offline and
    /// holds at the chamber until it fires, runs out or is cancelled.
    pub hold: Option<Arc<Hold>>,
    /// Whether the pull was requested in global chat (vs whisper or HTTP API).
    pub from_public: bool,
}

impl Job {
    /// Whether a pull confirmation (`<player>, pulled`) may go to global chat.
    pub fn asked_in_public(&self) -> bool {
        self.from_public || self.hold.as_ref().is_some_and(|h| h.get().fired_public)
    }
}

/// How long one extension of a hold may be apart from the last.
pub const HOLD_EXTEND_GAP: Duration = Duration::from_secs(10);
/// No hold is kept longer than this after it was made, extensions included.
pub const HOLD_LIMIT: Duration = Duration::from_secs(15 * 60);

/// An armed pull's or a standby's shared state: the queue, the running job
/// and the API all hold it, so the API can extend, fire or cancel a job
/// that is queued or already running.
#[derive(Debug)]
pub struct Hold(Mutex<HoldState>);

#[derive(Clone, Copy, Debug)]
pub struct HoldState {
    pub created: Instant,
    /// The hold runs out at this moment (wall clock).
    pub until: Instant,
    pub last_extended: Option<Instant>,
    /// A standby: hold even while the owner is online, until it is fired.
    /// Turns false (an armed pull) once the owner is seen offline.
    pub standby: bool,
    /// The owner asked to pull now.
    pub fire: bool,
    /// The standby was fired from global chat.
    pub fired_public: bool,
    pub cancelled: bool,
    /// The first click is under way: no more cancelling or extending.
    pub clicking: bool,
}

/// Holds are only ever compared by identity (a job's equality in tests).
impl PartialEq for Hold {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Hold {
    pub fn new(now: Instant, window: Duration, standby: bool) -> Arc<Self> {
        Arc::new(Self(Mutex::new(HoldState {
            created: now,
            until: now + window,
            last_extended: None,
            standby,
            fire: false,
            fired_public: false,
            cancelled: false,
            clicking: false,
        })))
    }

    pub fn get(&self) -> HoldState {
        *self.0.lock()
    }

    fn open(h: &HoldState) -> bool {
        !h.cancelled && !h.clicking
    }

    /// Run out `window` from `now` instead. At most once per
    /// [`HOLD_EXTEND_GAP`], never past [`HOLD_LIMIT`] after it was made.
    pub fn extend(&self, now: Instant, window: Duration) -> Result<(), Deny> {
        let mut h = self.0.lock();
        if !Self::open(&h) {
            return Err(Deny::AlreadyQueued);
        }
        if h.last_extended.is_some_and(|t| now < t + HOLD_EXTEND_GAP) {
            return Err(Deny::TooSoon);
        }
        if now + window > h.created + HOLD_LIMIT {
            return Err(Deny::HoldLimit);
        }
        h.until = now + window;
        h.last_extended = Some(now);
        Ok(())
    }

    /// Fire a standby: pull as soon as the owner and their pearl are there.
    /// False if there is nothing to fire: the job is clicking or cancelled,
    /// it was fired already, or it is an armed pull (which pulls by itself),
    /// so a repeated `/pull` isn't answered as if it queued something.
    pub fn fire(&self, public: bool) -> bool {
        let mut h = self.0.lock();
        let fires = Self::open(&h) && h.standby && !h.fire;
        if fires {
            h.fire = true;
            h.fired_public |= public;
        }
        fires
    }

    /// False if the first click started already (or it was cancelled).
    pub fn cancel(&self) -> bool {
        let mut h = self.0.lock();
        let open = Self::open(&h);
        h.cancelled |= open;
        open
    }

    /// The job is about to click: false if it was cancelled first.
    pub fn start_clicking(&self) -> bool {
        let mut h = self.0.lock();
        h.clicking = !h.cancelled;
        h.clicking
    }

    /// The owner went offline during a standby: it is an armed pull now.
    pub fn to_arm(&self) {
        self.0.lock().standby = false;
    }
}

/// Past this many tracked players, entries whose reply cooldown is over
/// are dropped (they no longer change any answer), and then the oldest.
const PRUNE_AT: usize = 1024;

/// FIFO queue with a cap. No cooldown between a player's pulls: a request
/// is queued at once (one job per player at a time).
#[derive(Default)]
pub struct Queue {
    jobs: VecDeque<Job>,
    cap: usize,
}

impl Queue {
    pub fn new(cap: usize) -> Self {
        Self {
            jobs: VecDeque::new(),
            cap,
        }
    }

    /// A new cap; jobs already queued stay.
    pub fn set_cap(&mut self, cap: usize) {
        self.cap = cap;
    }

    /// Queue a job. Returns its 1-based position.
    pub fn push(&mut self, job: Job) -> Result<usize, Deny> {
        if self.jobs.iter().any(|j| j.uuid == job.uuid) {
            return Err(Deny::AlreadyQueued);
        }
        if self.jobs.len() >= self.cap {
            return Err(Deny::QueueFull);
        }
        self.jobs.push_back(job);
        Ok(self.jobs.len())
    }

    pub fn pop(&mut self) -> Option<Job> {
        self.jobs.pop_front()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// The waiting jobs, next first.
    pub fn jobs(&self) -> impl Iterator<Item = &Job> {
        self.jobs.iter()
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// The newest job.
    pub fn last(&self) -> Option<&Job> {
        self.jobs.back()
    }

    /// Armed pulls and standbys waiting.
    pub fn armed(&self) -> usize {
        self.jobs.iter().filter(|j| j.hold.is_some()).count()
    }

    /// `player`'s queued job and its 1-based place.
    pub fn find(&self, player: Uuid) -> Option<(usize, &Job)> {
        self.jobs
            .iter()
            .enumerate()
            .find(|(_, j)| j.uuid == player)
            .map(|(i, j)| (i + 1, j))
    }

    /// Take `player`'s job out of the queue.
    pub fn remove(&mut self, player: Uuid) -> Option<Job> {
        let i = self.jobs.iter().position(|j| j.uuid == player)?;
        self.jobs.remove(i)
    }

    pub fn contains(&self, player: Uuid) -> bool {
        self.jobs.iter().any(|j| j.uuid == player)
    }

    /// Take out every job that isn't an armed pull or a standby (those wait
    /// for their owner by design, and outlive a reconnect until they run
    /// out). For a disconnect: a plain pull asked for before it is stale.
    pub fn take_unheld(&mut self) -> Vec<Job> {
        let (gone, kept): (Vec<_>, Vec<_>) = self.jobs.drain(..).partition(|j| j.hold.is_none());
        self.jobs = kept.into();
        gone
    }

    /// Take out the armed pulls and standbys that ran out while waiting in
    /// line (a running job reports its own), so they don't hold a place or
    /// an arm slot until the bot gets to them.
    pub fn take_expired(&mut self, now: Instant) -> Vec<Job> {
        let expired = |j: &Job| j.hold.as_ref().is_some_and(|h| now >= h.get().until);
        if !self.jobs.iter().any(expired) {
            return Vec::new();
        }
        let (gone, kept): (Vec<_>, Vec<_>) = self.jobs.drain(..).partition(expired);
        self.jobs = kept.into();
        gone
    }
}

/// At most one reply of each kind per player per cooldown, so nobody can
/// make the bot spam (and get it kicked for spam); a command inside the
/// cooldown still works, it just gets no answer. Different kinds don't
/// block each other: "named" and then "on my way" are both said. Wall-clock
/// time.
#[derive(Default)]
pub struct Replies {
    last: HashMap<(Uuid, &'static str), Instant>,
    cooldown: Duration,
}

impl Replies {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            last: HashMap::new(),
            cooldown,
        }
    }

    pub fn set_cooldown(&mut self, cooldown: Duration) {
        self.cooldown = cooldown;
    }

    /// Whether `player` gets an answer of this `kind` now.
    pub fn reply(&mut self, player: Uuid, kind: &'static str, now: Instant) -> bool {
        let key = (player, kind);
        if self
            .last
            .get(&key)
            .is_some_and(|&last| now < last + self.cooldown)
        {
            return false;
        }
        if !self.last.contains_key(&key) && self.last.len() >= PRUNE_AT {
            let cooldown = self.cooldown;
            self.last.retain(|_, t| now < *t + cooldown);
            // all still in their cooldown (a long one): the oldest goes, so
            // the table never grows past the cap
            if self.last.len() >= PRUNE_AT
                && let Some(oldest) = self.last.iter().min_by_key(|(_, t)| **t).map(|(k, _)| *k)
            {
                self.last.remove(&oldest);
            }
        }
        self.last.insert(key, now);
        true
    }
}

/// Every chat line the bot sends goes through here, for two reasons.
///
/// Pacing: at most one line per [`OUTBOX_GAP`] ticks, whoever it is for, so
/// several players asking at once can't make the bot send a burst (a kick
/// for spam, or a flag for chat faster than a person types).
///
/// Attach: the attach drops every chat line the bot itself sends while a
/// person drives, so a "busy" or a late "failed: bot is being controlled"
/// would be lost. Those are held and sent after the detach.
///
/// Up to [`OUTBOX_CAP`] lines wait, for at most [`OUTBOX_TTL`] ticks. A new
/// line beyond the cap drops the oldest of the least important ones, or
/// itself if every waiting line matters more (dropped lines are counted).
#[derive(Default)]
pub struct Outbox {
    /// The tick each line was queued, its priority, and the line.
    held: VecDeque<(u64, u8, String)>,
    dropped: u64,
    /// The last line given to `send` was dropped.
    new_dropped: bool,
    /// The tick the last line went out.
    last_sent: Option<u64>,
}

pub const OUTBOX_CAP: usize = 8;
/// Ticks between two chat lines (1 s).
pub const OUTBOX_GAP: u64 = 20;
/// A held line older than this (2 min) is stale and dropped.
pub const OUTBOX_TTL: u64 = 2400;
/// Priorities: acks and answers, other lines, how a pull ended.
pub const PRIO_ACK: u8 = 0;
pub const PRIO_NORMAL: u8 = 1;
pub const PRIO_OUTCOME: u8 = 2;

impl Outbox {
    fn due(&self, tick: u64) -> bool {
        // a tick counter that went back (it never does) must not hold chat
        self.last_sent
            .is_none_or(|t| tick < t || tick >= t + OUTBOX_GAP)
    }

    /// The line to send now, if any: none while attached, while held lines
    /// wait to go out first, or less than [`OUTBOX_GAP`] ticks after the
    /// last line (it is held then, and comes out of [`Self::release`]).
    pub fn send(&mut self, attached: bool, tick: u64, line: String) -> Option<String> {
        self.send_prio(attached, tick, line, PRIO_NORMAL)
    }

    /// [`Self::send`] with a priority for when the queue is full.
    pub fn send_prio(
        &mut self,
        attached: bool,
        tick: u64,
        line: String,
        prio: u8,
    ) -> Option<String> {
        self.new_dropped = false;
        let before = self.held.len();
        self.held
            .retain(|(at, _, _)| tick.saturating_sub(*at) <= OUTBOX_TTL);
        self.dropped += (before - self.held.len()) as u64;
        if !attached && self.held.is_empty() && self.due(tick) {
            self.last_sent = Some(tick);
            return Some(line);
        }
        if self.held.len() >= OUTBOX_CAP {
            self.dropped += 1;
            let least = (0..self.held.len()).min_by_key(|&i| (self.held[i].1, i));
            match least {
                Some(i) if self.held[i].1 <= prio => {
                    self.held.remove(i);
                }
                _ => {
                    self.new_dropped = true;
                    return None;
                }
            }
        }
        self.held.push_back((tick, prio, line));
        None
    }

    /// The next held line to send at `tick` (none while attached).
    pub fn release(&mut self, attached: bool, tick: u64) -> Option<String> {
        if attached || !self.due(tick) {
            return None;
        }
        while let Some((at, _, line)) = self.held.pop_front() {
            if tick.saturating_sub(at) <= OUTBOX_TTL {
                self.last_sent = Some(tick);
                return Some(line);
            }
            self.dropped += 1;
        }
        None
    }

    /// Drop the held lines: the connection they were for is gone.
    pub fn clear(&mut self) {
        self.held.clear();
        self.last_sent = None;
    }

    #[cfg(test)]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Whether the last line given to `send` was dropped.
    pub fn new_dropped(&self) -> bool {
        self.new_dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_wait_for_the_detach_and_go_out_spaced() {
        let mut o = Outbox::default();
        // not attached: straight out
        assert_eq!(o.send(false, 0, "a".into()), Some("a".to_owned()));
        // attached: held (the bot's chat would be dropped), up to the cap
        for i in 0..OUTBOX_CAP + 3 {
            assert_eq!(o.send(true, 50, format!("m{i}")), None);
        }
        assert_eq!(o.dropped(), 3);
        assert_eq!(o.release(true, 100), None, "still attached");
        // after the detach, oldest first, one per gap
        assert_eq!(
            o.release(false, 200),
            Some("m3".to_owned()),
            "the oldest went"
        );
        assert_eq!(o.release(false, 201), None);
        // a new reply queues behind the held ones
        assert_eq!(o.send(false, 201, "late".into()), None);
        let mut out = Vec::new();
        for t in 200 + OUTBOX_GAP..200 + OUTBOX_GAP * 20 {
            out.extend(o.release(false, t));
        }
        let want: Vec<String> = (4..OUTBOX_CAP + 3)
            .map(|i| format!("m{i}"))
            .chain(["late".to_owned()])
            .collect();
        assert_eq!(out, want);
        assert_eq!(o.send(false, 9000, "b".into()), Some("b".to_owned()));
    }

    #[test]
    fn a_full_queue_keeps_the_outcomes() {
        let mut o = Outbox::default();
        for i in 0..OUTBOX_CAP {
            let prio = if i == 0 { PRIO_OUTCOME } else { PRIO_ACK };
            assert_eq!(o.send_prio(true, 0, format!("m{i}"), prio), None);
        }
        // an ack drops the oldest ack, never the outcome
        assert_eq!(o.send_prio(true, 0, "ack".into(), PRIO_ACK), None);
        // fill the rest with outcomes: then an ack is the one dropped
        for i in 0..OUTBOX_CAP - 1 {
            o.send_prio(true, 0, format!("o{i}"), PRIO_OUTCOME);
        }
        assert_eq!(o.send_prio(true, 0, "late ack".into(), PRIO_ACK), None);
        let mut out = Vec::new();
        for t in 1..OUTBOX_GAP * 20 {
            out.extend(o.release(false, t * OUTBOX_GAP));
        }
        assert_eq!(out.len(), OUTBOX_CAP);
        assert_eq!(out[0], "m0");
        assert!(
            out.iter().all(|l| l == "m0" || l.starts_with('o')),
            "{out:?}"
        );
    }

    #[test]
    fn a_full_queue_of_stale_lines_takes_a_new_one() {
        let mut o = Outbox::default();
        for i in 0..OUTBOX_CAP {
            o.send_prio(true, 0, format!("o{i}"), PRIO_OUTCOME);
        }
        assert_eq!(
            o.send_prio(true, OUTBOX_TTL + 1, "ack".into(), PRIO_ACK),
            None
        );
        assert!(!o.new_dropped(), "the stale ones went, not the new line");
        assert_eq!(o.release(false, OUTBOX_TTL + 2), Some("ack".to_owned()));
    }

    #[test]
    fn stale_held_lines_are_dropped() {
        let mut o = Outbox::default();
        assert_eq!(o.send(true, 0, "old".into()), None);
        assert_eq!(o.send(true, OUTBOX_TTL, "new".into()), None);
        assert_eq!(o.release(false, OUTBOX_TTL + 1), Some("new".to_owned()));
        assert_eq!(o.dropped(), 1);
    }

    /// Lines to different players at once still go out one per gap, with
    /// nobody attached.
    #[test]
    fn chat_is_paced_even_when_nobody_is_attached() {
        let mut o = Outbox::default();
        assert_eq!(o.send(false, 100, "one".into()), Some("one".to_owned()));
        assert_eq!(o.send(false, 100, "two".into()), None, "same tick");
        assert_eq!(o.send(false, 105, "three".into()), None, "inside the gap");
        assert_eq!(o.release(false, 100 + OUTBOX_GAP - 1), None);
        assert_eq!(
            o.release(false, 100 + OUTBOX_GAP),
            Some("two".to_owned()),
            "in order"
        );
        assert_eq!(o.release(false, 100 + OUTBOX_GAP + 1), None);
        let later = 100 + 2 * OUTBOX_GAP;
        assert_eq!(o.release(false, later), Some("three".to_owned()));
        // the gap counts from a released line too
        assert_eq!(o.send(false, later + 1, "four".into()), None);
        // a disconnect drops what is held and the pacing with it
        o.clear();
        assert_eq!(o.release(false, later + OUTBOX_GAP), None);
        assert_eq!(o.send(false, 3, "new".into()), Some("new".to_owned()));
    }

    #[test]
    fn a_disconnect_takes_plain_pulls_and_keeps_holds() {
        let t0 = Instant::now();
        let mut q = Queue::new(8);
        q.push(job(1)).unwrap();
        q.push(Job {
            hold: Some(Hold::new(t0, Duration::from_secs(120), true)),
            ..job(2)
        })
        .unwrap();
        q.push(job(3)).unwrap();
        let gone: Vec<Uuid> = q.take_unheld().iter().map(|j| j.uuid).collect();
        assert_eq!(gone, [Uuid::from_u128(1), Uuid::from_u128(3)]);
        assert_eq!((q.len(), q.armed()), (1, 1));
        assert!(q.take_unheld().is_empty());
    }

    fn job(n: u128) -> Job {
        Job {
            player: format!("p{n}"),
            uuid: Uuid::from_u128(n),
            trapdoor: BlockPos::new(0, 0, 0),
            pearl_uuid: Uuid::from_u128(n + 100),
            label: None,
            hold: None,
            from_public: false,
        }
    }

    #[test]
    fn holds_extend_fire_and_cancel_within_limits() {
        let t0 = Instant::now();
        let w = Duration::from_secs(120);
        let h = Hold::new(t0, w, true);
        assert!(h.get().standby && h.get().until == t0 + w);
        // the first extension may come at once, then one per 10 s
        assert_eq!(h.extend(t0 + secs(1.), w), Ok(()));
        assert_eq!(h.get().until, t0 + secs(121.));
        assert_eq!(h.extend(t0 + secs(10.9), w), Err(Deny::TooSoon));
        assert_eq!(h.extend(t0 + secs(11.), w), Ok(()));
        // never past 15 minutes after it was made
        assert_eq!(h.extend(t0 + secs(780.), w), Ok(()));
        assert_eq!(h.extend(t0 + secs(790.), w), Err(Deny::HoldLimit));
        assert_eq!(Refusal::Denied(Deny::HoldLimit).status(), 409);
        assert_eq!(Refusal::Denied(Deny::TooSoon).status(), 429);
        assert_eq!(Refusal::Denied(Deny::TooSoon).to_string(), "too soon");
        // fire, then the click starts: nothing can be cancelled or extended
        assert!(h.fire(false) && h.get().fire && !h.get().fired_public);
        assert!(h.start_clicking());
        assert!(!h.cancel() && !h.get().cancelled);
        assert_eq!(h.extend(t0 + secs(800.), w), Err(Deny::AlreadyQueued));
        assert!(!h.fire(true) && !h.get().fired_public);
        // cancelled before the click: the click never starts
        let h = Hold::new(t0, w, true);
        assert!(h.cancel());
        assert!(!h.start_clicking() && !h.fire(true));
    }

    /// Only an open standby that wasn't fired yet fires: a second `/pull`,
    /// or a `/pull` on an armed pull, queues nothing new.
    #[test]
    fn a_hold_fires_once_and_only_as_a_standby() {
        let t0 = Instant::now();
        let w = Duration::from_secs(120);
        let standby = Hold::new(t0, w, true);
        assert!(standby.fire(true));
        assert!(!standby.fire(false), "fired already");
        assert!(
            standby.get().fire && standby.get().fired_public,
            "and stays fired"
        );
        // an armed pull pulls by itself when its owner is there
        let armed = Hold::new(t0, w, false);
        assert!(!armed.fire(true) && !armed.get().fire && !armed.get().fired_public);
        // a standby whose owner left is an armed pull from then on
        let left = Hold::new(t0, w, true);
        left.to_arm();
        assert!(!left.get().standby);
        assert!(!left.fire(true) && !left.get().fire);
    }

    #[test]
    fn expired_holds_leave_the_queue() {
        let t0 = Instant::now();
        let w = Duration::from_secs(120);
        let mut q = Queue::new(8);
        let held = |n, standby| Job {
            hold: Some(Hold::new(t0, w, standby)),
            ..job(n)
        };
        q.push(job(1)).unwrap();
        q.push(held(2, false)).unwrap();
        q.push(held(3, true)).unwrap();
        assert!(q.take_expired(t0 + secs(119.)).is_empty());
        // one of them was extended: it stays
        let extended = q.find(Uuid::from_u128(3)).unwrap().1.hold.clone().unwrap();
        extended.extend(t0 + secs(60.), w).unwrap();
        let gone = q.take_expired(t0 + secs(120.));
        assert_eq!(
            gone.iter().map(|j| j.uuid).collect::<Vec<_>>(),
            [Uuid::from_u128(2)]
        );
        assert_eq!((q.len(), q.armed()), (2, 1));
        assert_eq!(
            q.find(Uuid::from_u128(3)).map(|(i, _)| i),
            Some(2),
            "order kept"
        );
        assert_eq!(q.take_expired(t0 + secs(180.)).len(), 1);
        assert_eq!(q.pop().map(|j| j.uuid), Some(Uuid::from_u128(1)));
    }

    #[test]
    fn queue_finds_and_removes_one_player() {
        let mut q = Queue::new(8);
        q.push(job(1)).unwrap();
        q.push(job(2)).unwrap();
        q.push(job(3)).unwrap();
        assert_eq!(q.find(Uuid::from_u128(2)).map(|(i, _)| i), Some(2));
        assert_eq!(
            q.remove(Uuid::from_u128(2)).map(|j| j.uuid),
            Some(Uuid::from_u128(2))
        );
        assert_eq!(q.find(Uuid::from_u128(3)).map(|(i, _)| i), Some(2));
        assert!(q.remove(Uuid::from_u128(2)).is_none());
        assert_eq!(q.len(), 2);
    }

    #[test]
    fn parses_commands() {
        assert_eq!(
            parse("pull", &Commands::default(), true),
            Some(Command::Pull(None))
        );
        assert_eq!(
            parse("  PULL base ", &Commands::default(), true),
            Some(Command::Pull(Some("base".into())))
        );
        assert_eq!(
            parse("label home", &Commands::default(), true),
            Some(Command::Label("home".into()))
        );
        for alias in ["pearl", "tp", "teleport", "warp", "home", "load"] {
            assert_eq!(
                parse(alias, &Commands::default(), true),
                Some(Command::Pull(None)),
                "{alias}"
            );
        }
        assert_eq!(
            parse("load base", &Commands::default(), true),
            Some(Command::Pull(Some("base".into())))
        );
        assert_eq!(
            parse("name base", &Commands::default(), true),
            Some(Command::Label("base".into()))
        );
        assert_eq!(parse("label", &Commands::default(), true), None);
        assert_eq!(
            parse("base hogwarts", &Commands::default(), true),
            Some(Command::Label("hogwarts".into()))
        );
        assert_eq!(
            parse("forget", &Commands::default(), true),
            Some(Command::Forget(None))
        );
        assert_eq!(
            parse("forget old", &Commands::default(), true),
            Some(Command::Forget(Some("old".into())))
        );
        assert_eq!(parse("pull a b", &Commands::default(), true), None);
        let loose = |t| parse(t, &Commands::default(), false);
        assert_eq!(loose("pull a b c"), Some(Command::Pull(Some("a".into()))));
        assert_eq!(loose("pull"), Some(Command::Pull(None)));
        assert_eq!(loose("label a b"), Some(Command::Label("a".into())));
        assert_eq!(loose("forget a b"), Some(Command::Forget(Some("a".into()))));
        assert_eq!(
            loose("load crew ide,ldejnfrkl"),
            Some(Command::Pull(Some("crew".into())))
        );
        assert_eq!(parse("hello", &Commands::default(), true), None);
        assert_eq!(parse("", &Commands::default(), true), None);
    }

    #[test]
    fn queue_is_fifo_and_capped() {
        let mut q = Queue::new(2);
        assert_eq!(q.push(job(1)), Ok(1));
        assert_eq!(q.push(job(1)), Err(Deny::AlreadyQueued));
        assert_eq!(q.push(job(2)), Ok(2));
        assert_eq!(q.push(job(3)), Err(Deny::QueueFull));
        assert_eq!(q.pop().unwrap().uuid, Uuid::from_u128(1));
        assert_eq!(q.pop().unwrap().uuid, Uuid::from_u128(2));
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
    }

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    /// No cooldown between pulls: the next request is queued at once.
    #[test]
    fn no_pull_cooldown() {
        let mut q = Queue::new(8);
        q.push(job(1)).unwrap();
        assert_eq!(q.push(job(1)), Err(Deny::AlreadyQueued));
        q.pop();
        assert_eq!(q.push(job(1)), Ok(1));
    }

    /// One reply of a kind per cooldown per player, then nothing until it's
    /// over (so it can't be used to make the bot spam); other kinds go on.
    #[test]
    fn one_reply_per_cooldown() {
        let t0 = Instant::now();
        let mut r = Replies::new(secs(10.));
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert!(r.reply(a, "pull", t0));
        assert!(!r.reply(a, "pull", t0 + secs(0.05)));
        assert!(!r.reply(a, "pull", t0 + secs(9.9)));
        assert!(r.reply(b, "pull", t0 + secs(1.)));
        assert!(r.reply(a, "pull", t0 + secs(10.)));
        assert!(!r.reply(a, "pull", t0 + secs(13.2)));
        // another kind of answer isn't held back by the first
        assert!(r.reply(a, "label", t0 + secs(13.3)));
        assert!(!r.reply(a, "label", t0 + secs(14.)));
    }

    /// The reply table drops players whose cooldown is over, so it doesn't
    /// grow with every player the bot ever answered.
    #[test]
    fn reply_table_is_pruned() {
        let t0 = Instant::now();
        let mut r = Replies::new(secs(10.));
        for n in 0..PRUNE_AT as u128 {
            r.reply(Uuid::from_u128(n), "pull", t0);
        }
        let later = t0 + secs(11.);
        assert!(r.reply(Uuid::from_u128(9999), "pull", later));
        assert_eq!(r.last.len(), 1);
        assert!(!r.reply(Uuid::from_u128(9999), "pull", later));
    }

    #[test]
    fn reply_table_stays_under_the_cap_inside_the_cooldown() {
        let t0 = Instant::now();
        let mut r = Replies::new(secs(1000.));
        for n in 0..PRUNE_AT as u128 * 3 {
            r.reply(Uuid::from_u128(n), "pull", t0 + secs(n as f64 / 100.));
        }
        assert!(r.last.len() <= PRUNE_AT, "{}", r.last.len());
    }

    #[test]
    fn a_chamber_far_from_the_bot_is_refused() {
        use crate::registry::Chamber;
        let me = Uuid::from_u128(1);
        let mut registry = Registry::default();
        registry.upsert(Chamber {
            pos: BlockPos::new(0, 64, 0),
            trapdoor: BlockPos::new(0, 65, 0),
            owner: me,
            pearl_uuid: Uuid::from_u128(100),
            label: None,
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        let mut q = Queue::new(2);
        let req = |from| {
            (
                (me, "me".to_owned()),
                (None, UnknownLabel::Nearest),
                (from, None),
            )
        };
        let (who, label, at) = req(BlockPos::new(3000, 64, 0));
        let r = request_pull(&registry, &mut q, who, label, at, None, false);
        assert_eq!(r, Err(Refusal::Away));
        assert!(q.is_empty());
        let (who, label, at) = req(BlockPos::new(MAX_PULL_DISTANCE, 64, 0));
        assert_eq!(request_pull(&registry, &mut q, who, label, at, None, false), Ok(1));
    }

    /// The refusal of a full queue is told even when the chat outbox is full
    /// of acknowledgements.
    #[test]
    fn a_refusal_outranks_the_acks_in_a_full_outbox() {
        let mut o = Outbox::default();
        for i in 0..OUTBOX_CAP {
            o.send_prio(true, 0, format!("ack{i}"), PRIO_ACK);
        }
        assert_eq!(o.send_prio(true, 0, "queue full".into(), PRIO_OUTCOME), None);
        assert!(!o.new_dropped(), "kept");
    }

    #[test]
    fn request_pull_checks_ownership_and_queue() {
        use crate::registry::Chamber;
        let (me, other) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut registry = Registry::default();
        registry.upsert(Chamber {
            pos: BlockPos::new(0, 64, 0),
            trapdoor: BlockPos::new(0, 65, 0),
            owner: me,
            pearl_uuid: Uuid::from_u128(100),
            label: None,
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        let mut q = Queue::new(1);
        let from = BlockPos::new(0, 64, 0);
        let other_req = (other, "other".to_owned());
        let me_req = (me, "me".to_owned());
        let nearest = |label| (label, UnknownLabel::Nearest);
        let r = request_pull(
            &registry,
            &mut q,
            other_req.clone(),
            nearest(None),
            (from, None),
            None,
            false,
        );
        assert_eq!(r, Err(Refusal::NoChamber));
        assert_eq!(r.unwrap_err().status(), 404);
        assert_eq!(
            request_pull(
                &registry,
                &mut q,
                me_req.clone(),
                nearest(None),
                (from, None),
                None,
                false,
            ),
            Ok(1)
        );
        assert!(q.contains(me) && q.len() == 1);
        let again = request_pull(
            &registry,
            &mut q,
            me_req.clone(),
            nearest(None),
            (from, None),
            None,
            false,
        );
        assert_eq!(again.unwrap_err().status(), 409);
        q.pop();
        let at_once = request_pull(
            &registry,
            &mut q,
            me_req,
            nearest(None),
            (from, None),
            None,
            false,
        );
        assert_eq!(at_once, Ok(1), "no cooldown between pulls");
        q.pop();
        assert_eq!(Refusal::Denied(Deny::QueueFull).status(), 503);
        assert_eq!(Refusal::NotOnline.status(), 409);
        // a label from someone with no chambers: none here; from an owner
        // whose chambers have other labels (and someone else's has it): theirs
        let none = request_pull(
            &registry,
            &mut q,
            other_req,
            nearest(Some("base")),
            (from, None),
            None,
            false,
        );
        assert_eq!(none, Err(Refusal::NoChamber));
        registry.upsert(Chamber {
            pos: BlockPos::new(9, 64, 0),
            trapdoor: BlockPos::new(9, 65, 0),
            owner: other,
            pearl_uuid: Uuid::from_u128(200),
            label: Some("base".into()),
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        let me_req = (me, "me".to_owned());
        let label = nearest(Some("base"));
        let named = request_pull(&registry, &mut q, me_req, label, (from, None), None, true);
        assert_eq!(named, Ok(1));
        assert!(q.last().is_some_and(Job::asked_in_public));
        assert_eq!(q.last().map(|j| j.trapdoor.x), Some(0));
        // the API's rule: a label that names none of their chambers is
        // refused (404), never another chamber pulled instead
        q.pop();
        let me_req = (me, "me".to_owned());
        let strict = (Some("base"), UnknownLabel::Refuse);
        let refused = request_pull(&registry, &mut q, me_req, strict, (from, None), None, false);
        assert_eq!(refused, Err(Refusal::NoChamber));
        assert!(q.is_empty());
        assert_eq!(
            check_label(&registry, me, Some("base"), (from, None)),
            Err(Refusal::NoChamber)
        );
        assert_eq!(check_label(&registry, me, None, (from, None)), Ok(()));
        assert_eq!(
            check_label(&registry, other, Some("BASE"), (from, None)),
            Ok(()),
            "their own label, any case"
        );
        // chambers only in another world: a refusal of its own
        q.pop();
        let end = Some("minecraft:the_end");
        let mut elsewhere = Registry::default();
        let mut c = registry.chambers[0].clone();
        c.dimension = Some("minecraft:overworld".into());
        elsewhere.upsert(c);
        let me_req = (me, "me".to_owned());
        let r = request_pull(
            &elsewhere,
            &mut q,
            me_req,
            nearest(None),
            (from, end),
            None,
            false,
        );
        assert_eq!(r, Err(Refusal::OtherWorld));
        assert_eq!(r.unwrap_err().status(), 404);
    }

    #[test]
    fn too_far_handles_extreme_coordinates() {
        let a = BlockPos::new(i32::MAX, 64, 0);
        let b = BlockPos::new(i32::MIN, 64, 0);
        assert!(too_far(a, b));
        assert!(!too_far(BlockPos::new(0, 64, 0), BlockPos::new(300, 64, 0)));
        assert!(too_far(BlockPos::new(0, 64, 0), BlockPos::new(301, 64, 0)));
    }

    #[test]
    fn full_reply_table_does_not_evict_others_on_spam() {
        let t0 = Instant::now();
        let mut replies = Replies::new(Duration::from_secs(60));
        for i in 0..PRUNE_AT {
            assert!(replies.reply(Uuid::from_u128(i as u128), "refused", t0));
        }
        let spammer = Uuid::from_u128(0);
        assert!(!replies.reply(spammer, "refused", t0 + Duration::from_secs(1)));
        assert_eq!(replies.last.len(), PRUNE_AT);
        for i in 1..PRUNE_AT {
            assert!(!replies.reply(Uuid::from_u128(i as u128), "refused", t0 + Duration::from_secs(1)));
        }
    }

    #[test]
    fn outbox_due_guards_backward_tick_and_exact_gap() {
        let mut ob = Outbox::default();
        assert_eq!(ob.send(false, 100, "a".into()), Some("a".into()));
        assert_eq!(ob.send(false, 100, "b".into()), None);
        assert!(ob.due(50), "backward tick");
        assert!(!ob.due(100 + OUTBOX_GAP - 1));
        assert!(ob.due(100 + OUTBOX_GAP));
    }
}
