use std::time::Duration;

use super::*;
use crate::bot_api::held_job;
use crate::job::{Home, home_to_walk, settle_home, walk_home};
use crate::pull::Verify;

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
    queue.push(job(other, None)).unwrap();
    queue.push(job(me, Some(hold.clone()))).unwrap();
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
    assert!(
        !public_word_is_talk(&r, me, "up", (from, None)),
        "none: refused as before"
    );
    r.chambers.push(chamber(0, None));
    assert!(
        !public_word_is_talk(&r, me, "up", (from, None)),
        "one: pulls it"
    );
    r.chambers.push(chamber(4, Some("base")));
    assert!(public_word_is_talk(&r, me, "up", (from, None)));
    assert!(
        !public_word_is_talk(&r, me, "Base", (from, None)),
        "a real label"
    );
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
    assert!(
        label_fits_held(&r, me, Some("pls"), (from, None), held),
        "unknown word"
    );
    assert!(label_fits_held(&r, me, Some("BASE"), (from, None), held));
    r.chambers[0].label = Some("farm".into());
    assert!(
        !label_fits_held(&r, me, Some("farm"), (from, None), held),
        "another chamber"
    );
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
    settle_home(
        &mut inner,
        configured,
        BlockPos::new(1_000_090, 64, 0),
        None,
    );
    assert_eq!(inner.home, Some(home));
    // a configured home by the bot's spot stays, however far the chambers
    let home = BlockPos::new(1_000_150, 64, 0);
    let mut inner = Inner::default();
    let configured = Some(home);
    inner.registry.chambers.push(chamber(1_000_000));
    settle_home(
        &mut inner,
        configured,
        BlockPos::new(1_000_090, 64, 0),
        None,
    );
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
        assert_eq!(
            heard(&cfg, line),
            Some(("Bob".into(), false, pull(None))),
            "{line}"
        );
    }
    assert_eq!(
        heard(&cfg, "Bob whispers to you: load Spawn"),
        Some(("Bob".into(), false, pull(Some("Spawn"))))
    );
    // vanilla-ish and plugin forms
    for line in ["Bob -> me: load", "Bob whispered to you: load"] {
        assert_eq!(
            heard(&cfg, line),
            Some(("Bob".into(), false, pull(None))),
            "{line}"
        );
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
        assert_eq!(
            heard(&cfg, &line),
            Some(("Bob".into(), false, pull(label))),
            "{text:?}"
        );
    }
}

#[test]
fn pearlplus_command_boundary_is_exact() {
    let cfg = chat::ChatConfig::default();
    for text in [
        "loader",
        "loading Spawn",
        "!load Spawn",
        "load,",
        "unload",
        "reload Spawn",
        "loa",
    ] {
        assert_eq!(
            heard(&cfg, &format!("Bob whispers: {text}")),
            None,
            "{text}"
        );
    }
}

#[test]
fn pearlplus_trailing_text_is_ignored_unless_strict() {
    // Pearl+ takes "load crew xk3j9" by whisper and in public chat (what
    // players add to get past 2b2t's repeated-message filter). So do we,
    // unless `chat.strict` is on.
    let mut cfg = chat::ChatConfig {
        public_commands: true,
        public_system_chat: true,
        ..Default::default()
    };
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
    assert_eq!(
        heard(&cfg, "Bob whispers: load"),
        Some(("Bob".into(), false, pull(None)))
    );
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
    assert_eq!(
        heard(&cfg, "<Bob> load Spawn"),
        None,
        "public_system_chat off"
    );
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
    assert_eq!(
        heard(&cfg, "<Bob> load Spawn"),
        None,
        "prefix required once set"
    );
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
    let cfg = chat::ChatConfig {
        public_commands: true,
        public_system_chat: true,
        ..Default::default()
    };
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
    let picked = |label| {
        r.choose_to_pull(me, label, at.0, at.1)
            .map(|c| c.trapdoor.x)
    };
    assert_eq!(picked(None), Some(5), "bare load: the nearest");
    assert_eq!(picked(Some("spawn")), Some(30), "keyword is case-blind");
    assert_eq!(
        picked(Some("Forbidden")),
        Some(5),
        "unknown word: the nearest"
    );
    assert!(public_word_is_talk(&r, me, "Forbidden", at));
    assert!(!public_word_is_talk(&r, me, "Spawn", at));
    // chat.unknown_label "refuse": the word must name a chamber
    assert!(r.choose(me, Some("Forbidden"), at.0, at.1).is_none());
    assert_eq!(
        r.choose(me, Some("spawn"), at.0, at.1)
            .map(|c| c.trapdoor.x),
        Some(30)
    );
    let c: chat::ChatConfig = serde_json::from_str(r#"{"unknown_label": "refuse"}"#).unwrap();
    assert_eq!(c.unknown_label, chat::UnknownLabel::Refuse);
    assert_eq!(
        chat::ChatConfig::default().unknown_label,
        chat::UnknownLabel::Nearest
    );
    assert!(serde_json::from_str::<chat::ChatConfig>(r#"{"unknown_label": "x"}"#).is_err());
    r.chambers.pop();
    assert!(
        !public_word_is_talk(&r, me, "Forbidden", at),
        "one chamber: pulls it"
    );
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
    assert_eq!(v.poll(Duration::ZERO), pull::Step::Click);
    v.clicked(5);
    v.on_ack(6);
    // the server removes the pearl (packet handler and job both see it)
    registry.pearl_removed(pearl, 0, |_| true);
    v.on_pearl_removed();
    let mut outcome = None;
    for (i, t) in (1020..1100).step_by(10).enumerate() {
        v.on_server_time(t);
        v.on_owner_online(owner_stays || i < 1);
        if let pull::Step::Done(o) = v.poll(Duration::from_secs(1)) {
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
    inner.queue.push(job(1)).unwrap();
    assert!(inner.next_job(true).is_none());
    assert_eq!(inner.queue.len(), 1, "kept for after the detach");
    assert_eq!(
        inner.next_job(false).map(|j| j.uuid),
        Some(Uuid::from_u128(1))
    );
    inner.queue.push(job(2)).unwrap();
    inner.busy = true;
    assert!(inner.next_job(false).is_none());
}

#[test]
fn requests_during_an_attach_are_busy() {
    assert_eq!(Refusal::Busy.key(), "busy");
    assert_eq!(Refusal::Busy.to_string(), "busy");
    assert_eq!(Refusal::Busy.status(), 503);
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
        walk_home(
            walking,
            std::future::ready(()),
            std::future::pending(),
            stop
        )
        .await,
        Home::Attached
    );
    assert_eq!(stopped.get(), 1);
    // a new job on the way: dropped too, so the job starts from here
    let stop = || stopped.set(stopped.get() + 1);
    assert_eq!(
        walk_home(
            std::future::pending::<bool>(),
            std::future::pending(),
            std::future::ready(()),
            stop
        )
        .await,
        Home::NewJob
    );
    assert_eq!(stopped.get(), 2);
    // no attach: the walk's own result, the pathfinder left alone
    let stop = || stopped.set(stopped.get() + 1);
    assert_eq!(
        walk_home(
            std::future::ready(true),
            std::future::pending(),
            std::future::pending(),
            stop
        )
        .await,
        Home::Arrived
    );
    let stop = || stopped.set(stopped.get() + 1);
    assert_eq!(
        walk_home(
            std::future::ready(false),
            std::future::pending(),
            std::future::pending(),
            stop
        )
        .await,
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
