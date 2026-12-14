//! Parsing and authorising pull requests, and the job queue.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    sync::Arc,
    time::{Duration, Instant},
};

use azalea::BlockPos;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::{
    chat::{Commands, Word},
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

/// An empty whitelist lets everyone pull their own chambers; otherwise only
/// the listed players may use the bot at all.
pub fn whitelisted(whitelist: &HashSet<Uuid>, sender: Uuid) -> bool {
    whitelist.is_empty() || whitelist.contains(&sender)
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
    /// Stable name for the API.
    pub fn key(&self) -> &'static str {
        match self {
            Deny::AlreadyQueued => "already_queued",
            Deny::QueueFull => "queue_full",
            Deny::TooManyArmed => "too_many_holds",
            Deny::TooSoon => "too_soon",
            Deny::HoldLimit => "hold_limit",
        }
    }
}

impl fmt::Display for Deny {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Deny::AlreadyQueued => write!(f, "already queued"),
            Deny::QueueFull => write!(f, "queue full, try later"),
            Deny::TooManyArmed => write!(f, "too many holds waiting, try later"),
            Deny::TooSoon => write!(f, "too soon"),
            Deny::HoldLimit => write!(f, "hold limit"),
        }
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
    Denied(Deny),
    /// A person is attached to the bot: no pulls until they detach.
    Busy,
}

impl Refusal {
    /// Stable name for the API.
    pub fn key(&self) -> &'static str {
        match self {
            Refusal::NotOnline => "not_online",
            Refusal::NoChamber => "no_chamber",
            Refusal::OtherWorld => "other_world",
            Refusal::Denied(deny) => deny.key(),
            Refusal::Busy => "busy",
        }
    }

    /// The HTTP status the API answers with.
    pub fn status(&self) -> u16 {
        match self {
            Refusal::NotOnline | Refusal::Denied(Deny::AlreadyQueued | Deny::HoldLimit) => 409,
            Refusal::NoChamber | Refusal::OtherWorld => 404,
            Refusal::Denied(Deny::TooSoon) => 429,
            Refusal::Denied(Deny::QueueFull | Deny::TooManyArmed) | Refusal::Busy => 503,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Refusal::NotOnline => write!(f, "you must be online"),
            Refusal::NoChamber => write!(f, "you own no pearl here"),
            Refusal::OtherWorld => write!(f, "your pearls are in another world"),
            Refusal::Denied(deny) => deny.fmt(f),
            Refusal::Busy => write!(f, "busy"),
        }
    }
}

/// Queue a pull of `player`'s chamber (the one `pull [label]` picks). The
/// one path for whispers and the API. Returns the queue position.
/// Pull requests made while a person is attached to the bot are refused.
pub fn not_attached(attach_active: bool) -> Result<(), Refusal> {
    if attach_active {
        Err(Refusal::Busy)
    } else {
        Ok(())
    }
}

pub fn request_pull(
    registry: &Registry,
    queue: &mut Queue,
    (player, name): (Uuid, String),
    label: Option<&str>,
    (from, dimension): (BlockPos, Option<&str>),
    now: Instant,
    hold: Option<Arc<Hold>>,
) -> Result<usize, Refusal> {
    // the bot pulls where it stands: chambers elsewhere can't be reached
    let c = registry
        .choose_to_pull(player, label, from, dimension)
        .ok_or(if registry.owns_any(player) {
            Refusal::OtherWorld
        } else {
            Refusal::NoChamber
        })?;
    let job = Job {
        player: name,
        uuid: player,
        trapdoor: c.trapdoor,
        pearl_uuid: c.pearl_uuid,
        label: c.label.clone(),
        hold,
    };
    queue.push(job, now).map_err(Refusal::Denied)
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

    /// Pull as soon as the owner and their pearl are there. False if the
    /// job is clicking or cancelled already.
    pub fn fire(&self) -> bool {
        let mut h = self.0.lock();
        let open = Self::open(&h);
        h.fire |= open;
        open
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
/// are dropped (they no longer change any answer).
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

    /// Queue a job. Returns its 1-based position.
    pub fn push(&mut self, job: Job, _now: Instant) -> Result<usize, Deny> {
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

    /// Whether `player` gets an answer of this `kind` now.
    pub fn reply(&mut self, player: Uuid, kind: &'static str, now: Instant) -> bool {
        if self.last.len() >= PRUNE_AT {
            let cooldown = self.cooldown;
            self.last.retain(|_, t| now < *t + cooldown);
        }
        let key = (player, kind);
        if self.last.get(&key).is_some_and(|&last| now < last + self.cooldown) {
            return false;
        }
        self.last.insert(key, now);
        true
    }
}

/// Replies held while a person is attached: the attach drops every chat
/// line the bot itself sends while a person drives, so a "busy" or a late
/// "failed: bot is being controlled" would be lost. Held up to [`OUTBOX_CAP`] (later ones
/// dropped) and sent after the detach, one per [`OUTBOX_GAP`] ticks.
#[derive(Default)]
pub struct Outbox {
    held: VecDeque<String>,
    dropped: u64,
    last_release: Option<u64>,
}

pub const OUTBOX_CAP: usize = 8;
/// Ticks between two held replies sent after a detach.
pub const OUTBOX_GAP: u64 = 20;

impl Outbox {
    /// The line to send now, if any (none while attached, or while held
    /// lines wait to go out first).
    pub fn send(&mut self, attached: bool, line: String) -> Option<String> {
        if !attached && self.held.is_empty() {
            return Some(line);
        }
        if self.held.len() < OUTBOX_CAP {
            self.held.push_back(line);
        } else {
            self.dropped += 1;
        }
        None
    }

    /// The next held line to send at `tick` (none while attached).
    pub fn release(&mut self, attached: bool, tick: u64) -> Option<String> {
        if attached
            || self.held.is_empty()
            || self.last_release.is_some_and(|t| tick < t + OUTBOX_GAP)
        {
            return None;
        }
        self.last_release = Some(tick);
        self.held.pop_front()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_wait_for_the_detach_and_go_out_spaced() {
        let mut o = Outbox::default();
        // not attached: straight out
        assert_eq!(o.send(false, "a".into()), Some("a".to_owned()));
        // attached: held (the bot's chat would be dropped), up to the cap
        for i in 0..OUTBOX_CAP + 3 {
            assert_eq!(o.send(true, format!("m{i}")), None);
        }
        assert_eq!(o.dropped(), 3);
        assert_eq!(o.release(true, 100), None, "still attached");
        // after the detach, oldest first, one per gap
        assert_eq!(o.release(false, 200), Some("m0".to_owned()));
        assert_eq!(o.release(false, 201), None);
        // a new reply queues behind the held ones
        assert_eq!(o.send(false, "late".into()), None);
        let mut out = Vec::new();
        for t in 200 + OUTBOX_GAP..200 + OUTBOX_GAP * 20 {
            out.extend(o.release(false, t));
        }
        let want: Vec<String> = (1..OUTBOX_CAP)
            .map(|i| format!("m{i}"))
            .chain(["late".to_owned()])
            .collect();
        assert_eq!(out, want);
        assert_eq!(o.send(false, "b".into()), Some("b".to_owned()));
    }

    fn job(n: u128) -> Job {
        Job {
            player: format!("p{n}"),
            uuid: Uuid::from_u128(n),
            trapdoor: BlockPos::new(0, 0, 0),
            pearl_uuid: Uuid::from_u128(n + 100),
            label: None,
            hold: None,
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
        h.to_arm();
        assert!(!h.get().standby);
        // fire, then the click starts: nothing can be cancelled or extended
        assert!(h.fire() && h.get().fire);
        assert!(h.start_clicking());
        assert!(!h.cancel() && !h.get().cancelled);
        assert_eq!(h.extend(t0 + secs(800.), w), Err(Deny::AlreadyQueued));
        assert!(!h.fire());
        // cancelled before the click: the click never starts
        let h = Hold::new(t0, w, false);
        assert!(h.cancel());
        assert!(!h.start_clicking() && !h.fire());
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
        q.push(job(1), t0).unwrap();
        q.push(held(2, false), t0).unwrap();
        q.push(held(3, true), t0).unwrap();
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
        let t0 = Instant::now();
        let mut q = Queue::new(8);
        q.push(job(1), t0).unwrap();
        q.push(job(2), t0).unwrap();
        q.push(job(3), t0).unwrap();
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
    fn whitelist() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        assert!(whitelisted(&HashSet::new(), a));
        let wl = HashSet::from([a]);
        assert!(whitelisted(&wl, a));
        assert!(!whitelisted(&wl, b));
    }

    #[test]
    fn queue_is_fifo_and_capped() {
        let t0 = Instant::now();
        let mut q = Queue::new(2);
        assert_eq!(q.push(job(1), t0), Ok(1));
        assert_eq!(q.push(job(1), t0), Err(Deny::AlreadyQueued));
        assert_eq!(q.push(job(2), t0), Ok(2));
        assert_eq!(q.push(job(3), t0), Err(Deny::QueueFull));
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
        let t0 = Instant::now();
        let mut q = Queue::new(8);
        q.push(job(1), t0).unwrap();
        assert_eq!(q.push(job(1), t0), Err(Deny::AlreadyQueued));
        q.pop();
        assert_eq!(q.push(job(1), t0), Ok(1));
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
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        let t0 = Instant::now();
        let mut q = Queue::new(1);
        let from = BlockPos::new(0, 64, 0);
        let other_req = (other, "other".to_owned());
        let me_req = (me, "me".to_owned());
        let r = request_pull(&registry, &mut q, other_req.clone(), None, (from, None), t0, None);
        assert_eq!(r, Err(Refusal::NoChamber));
        assert_eq!(r.unwrap_err().status(), 404);
        assert_eq!(
            request_pull(&registry, &mut q, me_req.clone(), None, (from, None), t0, None),
            Ok(1)
        );
        assert!(q.contains(me) && q.len() == 1);
        let again = request_pull(&registry, &mut q, me_req.clone(), None, (from, None), t0, None);
        assert_eq!(again.unwrap_err().status(), 409);
        q.pop();
        let soon = t0 + secs(1.);
        let at_once = request_pull(&registry, &mut q, me_req, None, (from, None), soon, None);
        assert_eq!(at_once, Ok(1), "no cooldown between pulls");
        q.pop();
        assert_eq!(Refusal::Denied(Deny::QueueFull).status(), 503);
        assert_eq!(Refusal::NotOnline.status(), 409);
        // a label from someone with no chambers: none here; from an owner
        // whose chambers have other labels (and someone else's has it): theirs
        let none = request_pull(&registry, &mut q, other_req, Some("base"), (from, None), t0, None);
        assert_eq!(none, Err(Refusal::NoChamber));
        registry.upsert(Chamber {
            pos: BlockPos::new(9, 64, 0),
            trapdoor: BlockPos::new(9, 65, 0),
            owner: other,
            pearl_uuid: Uuid::from_u128(200),
            label: Some("base".into()),
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
        let me_req = (me, "me".to_owned());
        let later = t0 + secs(60.);
        let label = Some("base");
        let named = request_pull(&registry, &mut q, me_req, label, (from, None), later, None);
        assert_eq!(named, Ok(1));
        assert_eq!(q.last().map(|j| j.trapdoor.x), Some(0));
        // chambers only in another world: a refusal of its own
        q.pop();
        let end = Some("minecraft:the_end");
        let mut elsewhere = Registry::default();
        let mut c = registry.chambers[0].clone();
        c.dimension = Some("minecraft:overworld".into());
        elsewhere.upsert(c);
        let me_req = (me, "me".to_owned());
        let r = request_pull(&elsewhere, &mut q, me_req, None, (from, end), t0, None);
        assert_eq!(r, Err(Refusal::OtherWorld));
        assert_eq!(r.unwrap_err().status(), 404);
    }
}
