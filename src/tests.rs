use std::time::Duration;

use super::*;
use crate::bot_api::{BotView, PullRequest, held_job};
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
        from_public: false,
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
    assert!(h.fire(false) && hold.get().fire);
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
    let down = |b: &mut Backoff, t| b.down(t, RECONNECT_BASE, 0).unwrap();
    // connection failures and short sessions: 5, 10, 20 ... capped
    assert_eq!(down(&mut b, t0), secs(5));
    assert_eq!(down(&mut b, t0), secs(10));
    b.logged_in(t0);
    assert_eq!(
        down(&mut b, t0 + secs(30)),
        secs(20),
        "a quick session counts"
    );
    let waits: Vec<_> = (0..10).map(|_| down(&mut b, t0)).collect();
    assert_eq!(waits.last(), Some(&RECONNECT_MAX));
    assert!(waits.windows(2).all(|w| w[0] <= w[1]));
    // a stable session starts over
    b.logged_in(t0);
    assert_eq!(down(&mut b, t0 + STABLE_SESSION), secs(5));
    assert_eq!(down(&mut b, t0 + STABLE_SESSION), secs(10));
}

#[test]
fn reconnect_delay_and_attempts_are_the_admins() {
    let t0 = std::time::Instant::now();
    let secs = |s: u64| Duration::from_secs(s);
    // the first wait is the set delay, doubled from there
    let mut b = Backoff::default();
    assert_eq!(b.down(t0, secs(30), 0), Some(secs(30)));
    assert_eq!(b.down(t0, secs(30), 0), Some(secs(60)));
    // a delay over the usual cap is kept as it is
    let mut b = Backoff::default();
    assert_eq!(b.down(t0, secs(900), 0), Some(secs(900)));
    assert_eq!(b.down(t0, secs(900), 0), Some(secs(900)));
    // three attempts, then none; 0 is no limit
    let mut b = Backoff::default();
    let tries: Vec<_> = (0..5).map(|_| b.down(t0, secs(5), 3)).collect();
    assert_eq!(
        tries,
        [Some(secs(5)), Some(secs(10)), Some(secs(20)), None, None]
    );
    let mut b = Backoff::default();
    assert!((0..100).all(|_| b.down(t0, secs(5), 0).is_some()));
    // a stable session gives the attempts back
    let mut b = Backoff::default();
    for _ in 0..3 {
        b.down(t0, secs(5), 3);
    }
    b.logged_in(t0);
    assert_eq!(b.down(t0 + STABLE_SESSION, secs(5), 3), Some(secs(5)));
}

#[test]
fn a_public_pull_needs_a_chamber_name() {
    let me = Uuid::from_u128(1);
    let chamber = |x: i32, label: Option<&str>| Chamber {
        pos: BlockPos::new(x, 64, 0),
        trapdoor: BlockPos::new(x, 65, 0),
        owner: me,
        pearl_uuid: Uuid::from_u128(x as u128 + 10),
        label: label.map(str::to_owned),
        owner_name: None,
        seen_at: 0,
        dimension: None,
        removed_at: None,
    };
    let from = BlockPos::new(0, 64, 0);
    let mut r = Registry::default();
    assert!(!public_pull_named(&r, me, Some("base"), (from, None)));
    r.chambers.push(chamber(0, None));
    assert!(!public_pull_named(&r, me, None, (from, None)), "bare load");
    assert!(
        !public_pull_named(&r, me, Some("up"), (from, None)),
        "one unnamed chamber"
    );
    r.chambers.push(chamber(4, Some("base")));
    assert!(!public_pull_named(&r, me, None, (from, None)));
    assert!(!public_pull_named(&r, me, Some("up"), (from, None)));
    assert!(
        public_pull_named(&r, me, Some("Base"), (from, None)),
        "case-blind"
    );
    // another player's names don't count
    let mut other = chamber(8, Some("stash"));
    other.owner = Uuid::from_u128(2);
    r.chambers.push(other);
    assert!(!public_pull_named(&r, me, Some("stash"), (from, None)));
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
        owner_name: None,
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
        owner_name: None,
        seen_at: 0,
        dimension: None,
        removed_at: None,
    };
    let home_of = |inner: &Inner| inner.home.as_ref().map(|h| h.pos);
    let queue = config::HomePos::from_block(BlockPos::new(0, 63, 0));
    let spot = config::HomePos::new(1_000_005.85, 64.5, 3.2);
    // no home in the config: not the queue spot, but the spot by the chambers
    let mut inner = Inner::default();
    inner.registry.chambers.push(chamber(1_000_000));
    settle_home(&mut inner, None, queue, None);
    assert_eq!(home_of(&inner), None);
    settle_home(&mut inner, None, spot, None);
    assert_eq!(home_of(&inner), Some(spot), "keeps sub-block position");
    settle_home(
        &mut inner,
        None,
        config::HomePos::from_block(BlockPos::new(1_000_050, 64, 0)),
        None,
    );
    assert_eq!(home_of(&inner), Some(spot), "only once");
    // a configured home far from everything is replaced
    let mut inner = Inner::default();
    let configured = Some(queue);
    inner.registry.chambers.push(chamber(1_000_000));
    settle_home(&mut inner, configured, spot, None);
    assert_eq!(home_of(&inner), Some(spot));
    // a configured home near a chamber stays, wherever the bot is
    let home = config::HomePos::new(1_000_002.15, 64.0, 0.85);
    let mut inner = Inner::default();
    let configured = Some(home);
    inner.registry.chambers.push(chamber(1_000_000));
    settle_home(
        &mut inner,
        configured,
        config::HomePos::from_block(BlockPos::new(1_000_090, 64, 0)),
        None,
    );
    assert_eq!(home_of(&inner), Some(home));
    // a configured home by the bot's spot stays, however far the chambers
    let home = config::HomePos::from_block(BlockPos::new(1_000_150, 64, 0));
    let mut inner = Inner::default();
    let configured = Some(home);
    inner.registry.chambers.push(chamber(1_000_000));
    settle_home(
        &mut inner,
        configured,
        config::HomePos::from_block(BlockPos::new(1_000_090, 64, 0)),
        None,
    );
    assert_eq!(home_of(&inner), Some(home));
    // a chamber in another world doesn't make the queue spot home
    let mut inner = Inner::default();
    let mut end = chamber(10);
    end.dimension = Some("minecraft:the_end".into());
    inner.registry.chambers.push(end);
    settle_home(&mut inner, None, queue, Some("minecraft:overworld"));
    assert_eq!(home_of(&inner), None);
    settle_home(&mut inner, None, queue, Some("minecraft:the_end"));
    assert_eq!(home_of(&inner), Some(queue));
    let home = inner.home.as_ref().unwrap();
    assert_eq!(home.dimension, "minecraft:the_end", "home has its world");
    // no chambers yet: nothing to go by, no home
    let mut inner = Inner::default();
    settle_home(&mut inner, None, queue, None);
    assert_eq!(home_of(&inner), None);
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
        owner_name: None,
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
        owner_name: None,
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
    assert!(!public_pull_named(&r, me, Some("Forbidden"), at));
    assert!(public_pull_named(&r, me, Some("Spawn"), at));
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
    assert!(!public_pull_named(&r, me, Some("Forbidden"), at));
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
        owner_name: None,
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
    registry.sweep(100, (overworld, None), |_| Some(true), |_| owner_stays);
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
            owner_name: None,
            seen_at: 0,
            dimension: None,
            removed_at: None,
        });
    }
    let new = BlockPos::new(9, 65, 0);
    let new = (new, None);
    assert!(!under_limit(&registry, owner, new, 2), "a third chamber");
    let theirs = BlockPos::new(1, 65, 0);
    assert!(
        under_limit(&registry, owner, (theirs, None), 2),
        "a new pearl in one of theirs"
    );
    // the same spot in another world is not one of theirs
    let nether = Some("minecraft:the_nether");
    assert!(!under_limit(&registry, owner, (theirs, nether), 2));
    assert!(
        under_limit(
            &registry,
            owner,
            (theirs, Some(registry::DEFAULT_DIMENSION)),
            2
        ),
        "a chamber saved without a world is in the overworld"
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
        from_public: false,
    }
}

#[test]
fn global_chat_only_receives_player_pulled_for_public_pulls() {
    use crate::job::finish_goes_public;

    let mut public_job = job(1);
    public_job.from_public = true;
    assert!(finish_goes_public(&public_job, Outcome::Pulled));
    assert!(!finish_goes_public(
        &public_job,
        Outcome::Failed(pull::Reason::Stuck)
    ));
    assert!(!finish_goes_public(
        &public_job,
        Outcome::Failed(pull::Reason::Cancelled)
    ));

    let whisper_or_api = job(2);
    assert!(!finish_goes_public(&whisper_or_api, Outcome::Pulled));
    assert!(!finish_goes_public(
        &whisper_or_api,
        Outcome::Failed(pull::Reason::PearlMissing)
    ));

    // Standby created via API (from_public = false) then fired from global chat.
    let hold_pub = Hold::new(std::time::Instant::now(), ARM_WINDOW, true);
    assert!(hold_pub.fire(true));
    let standby_fired_public = Job {
        hold: Some(hold_pub),
        ..job(3)
    };
    assert!(finish_goes_public(&standby_fired_public, Outcome::Pulled));
    assert!(!finish_goes_public(
        &standby_fired_public,
        Outcome::Failed(pull::Reason::Flipped)
    ));

    // Standby fired via whisper or API never goes to global chat.
    let hold_msg = Hold::new(std::time::Instant::now(), ARM_WINDOW, true);
    assert!(hold_msg.fire(false));
    let standby_fired_msg = Job {
        hold: Some(hold_msg),
        ..job(4)
    };
    assert!(!finish_goes_public(&standby_fired_msg, Outcome::Pulled));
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
fn no_job_starts_while_an_autolog_leave_is_pending() {
    let mut inner = Inner {
        queue: Queue::new(8),
        ..Default::default()
    };
    inner.queue.push(job(1)).unwrap();
    inner.autolog.pending = Some(crate::autolog::Plan {
        message: "thunder".to_owned(),
        wait: None,
    });
    assert!(inner.next_job(false).is_none());
    assert_eq!(inner.queue.len(), 1, "kept, not failed");
    inner.autolog.pending = None;
    assert!(inner.next_job(false).is_some());
}

#[test]
fn a_stop_tells_each_online_owner_once() {
    let mut inner = Inner {
        queue: Queue::new(8),
        ..Default::default()
    };
    inner.running_job = Some(job(1));
    inner.queue.push(job(2)).unwrap();
    inner.queue.push(job(3)).unwrap();
    let text = "pull cancelled: the bot is restarting, ask again";
    let online = |u: Uuid| u != Uuid::from_u128(3);
    let lines = restart_notices(&inner, text, online);
    assert_eq!(lines.len(), 2, "p3 is offline");
    assert!(lines[0].contains("p1") && lines[0].contains(text));
    assert!(lines[1].contains("p2"));
    // a player running and queued again is told once
    inner.queue.remove(Uuid::from_u128(2));
    inner.queue.push(job(1)).unwrap();
    assert_eq!(restart_notices(&inner, text, online).len(), 1);
    assert!(restart_notices(&inner, "", online).is_empty(), "off");
    assert!(restart_notices(&Inner::default(), text, online).is_empty());
}

#[test]
fn a_login_after_a_queue_waits_for_the_queue_text() {
    let mut inner = Inner::default();
    let now = std::time::Instant::now();
    inner.session.logged_in(now);
    assert!(inner.in_game(), "the first login may be no queue");
    inner.session.on_text("Position in queue: 5", now);
    inner.session.disconnected();
    inner.session.logged_in(now);
    assert!(!inner.in_game(), "queued before: the text is still to come");
    inner.session.on_text("Connected to the server.", now);
    assert!(inner.in_game());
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
    let home = Some(config::HomePos::from_block(BlockPos::new(5, 64, 5)));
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

fn chamber_of(owner: Uuid, x: i32, label: Option<&str>) -> Chamber {
    Chamber {
        pos: BlockPos::new(x, 64, 0),
        trapdoor: BlockPos::new(x, 65, 0),
        owner,
        pearl_uuid: Uuid::from_u128(1000 + x as u128),
        label: label.map(str::to_owned),
        owner_name: None,
        seen_at: 0,
        dimension: None,
        removed_at: None,
    }
}

/// An API request from an online player called Alice, the bot at the
/// origin of the overworld.
fn api_request(player: Uuid, label: Option<&'static str>, kind: api::Kind) -> PullRequest<'static> {
    PullRequest {
        player,
        name: Some("Stored".into()),
        online: Some("Alice".into()),
        label,
        kind,
        at: (BlockPos::new(0, 64, 0), None),
        now: std::time::Instant::now(),
    }
}

fn api_inner(owner: Uuid) -> Inner {
    let mut inner = Inner {
        queue: Queue::new(4),
        ..Default::default()
    };
    inner.registry.upsert(chamber_of(owner, 0, None));
    inner.registry.upsert(chamber_of(owner, 40, Some("base")));
    inner
}

const ALREADY_QUEUED: Refusal = Refusal::Denied(request::Deny::AlreadyQueued);

/// `POST /pull?label=<name>` pulls the chamber it names or answers 404: it
/// never pulls another chamber instead, whatever `chat.unknown_label` is.
#[test]
fn the_api_pulls_the_chamber_it_names_or_none() {
    let me = Uuid::from_u128(1);
    let hooks = Webhooks::default();
    let mut inner = api_inner(me);
    let pull = |inner: &mut Inner, label| {
        bot_api::pull(inner, &hooks, api_request(me, label, api::Kind::Pull))
    };
    let missing = pull(&mut inner, Some("bsae")).err().unwrap();
    assert_eq!((missing.key(), missing.status()), ("no_chamber", 404));
    assert!(inner.queue.is_empty(), "nothing queued, not the nearest");
    assert!(inner.waiters.is_empty() && inner.pull_states.is_empty());
    // named (any case): that chamber, though the other one is nearer
    let queued = pull(&mut inner, Some("BASE"));
    assert!(matches!(queued, Ok(api::Queued::New(1, _))));
    assert_eq!(
        inner.queue.last().unwrap().trapdoor,
        BlockPos::new(40, 65, 0)
    );
    assert_eq!(
        inner.queue.last().unwrap().player,
        "Alice",
        "the tab list name"
    );
    assert_eq!(inner.pull_states[&me].state, "queued");
    // a second request while the first still waits for its answer: 409
    assert_eq!(pull(&mut inner, None).err(), Some(ALREADY_QUEUED));
    // no label: the nearest
    let mut inner = api_inner(me);
    assert!(matches!(pull(&mut inner, None), Ok(api::Queued::New(1, _))));
    assert_eq!(
        inner.queue.last().unwrap().trapdoor,
        BlockPos::new(0, 65, 0)
    );
    // a running job counts in the place
    let mut inner = api_inner(me);
    inner.busy = true;
    assert!(matches!(pull(&mut inner, None), Ok(api::Queued::New(2, _))));
    // their chambers are all in another world: 404, and it says so
    let mut inner = Inner {
        queue: Queue::new(4),
        ..Default::default()
    };
    let mut nether = chamber_of(me, 0, Some("base"));
    nether.dimension = Some("minecraft:the_nether".into());
    inner.registry.upsert(nether);
    let mut here = api_request(me, Some("base"), api::Kind::Pull);
    here.at.1 = Some("minecraft:overworld");
    let other = bot_api::pull(&mut inner, &hooks, here).err().unwrap();
    assert_eq!((other.key(), other.status()), ("other_world", 404));
    // no chambers at all
    let nobody = Uuid::from_u128(9);
    let none = bot_api::pull(
        &mut inner,
        &hooks,
        api_request(nobody, None, api::Kind::Pull),
    );
    assert_eq!(none.err(), Some(Refusal::NoChamber));
}

/// A plain pull needs the player online; an armed pull or a standby may be
/// made for a player who is offline (by the name the API has), up to
/// `MAX_ARMED` at once.
#[test]
fn the_api_arms_for_offline_players_up_to_a_cap() {
    let hooks = Webhooks::default();
    let players: Vec<Uuid> = (1..=3).map(Uuid::from_u128).collect();
    let mut inner = Inner {
        queue: Queue::new(8),
        ..Default::default()
    };
    for (i, &p) in players.iter().enumerate() {
        inner.registry.upsert(chamber_of(p, 10 * i as i32, None));
    }
    let offline = |player, kind| PullRequest {
        online: None,
        ..api_request(player, None, kind)
    };
    let pull = bot_api::pull(&mut inner, &hooks, offline(players[0], api::Kind::Pull));
    assert_eq!(pull.err(), Some(Refusal::NotOnline));
    let arm = bot_api::pull(&mut inner, &hooks, offline(players[0], api::Kind::Arm));
    assert!(matches!(arm, Ok(api::Queued::New(1, _))));
    let job = inner.queue.last().unwrap();
    assert_eq!(job.player, "Stored");
    assert!(job.hold.as_ref().is_some_and(|h| !h.get().standby));
    let standby = bot_api::pull(&mut inner, &hooks, offline(players[1], api::Kind::Standby));
    assert!(matches!(standby, Ok(api::Queued::New(2, _))));
    assert!(
        inner
            .queue
            .last()
            .unwrap()
            .hold
            .as_ref()
            .unwrap()
            .get()
            .standby
    );
    let third = bot_api::pull(&mut inner, &hooks, offline(players[2], api::Kind::Arm));
    assert_eq!(
        third.err(),
        Some(Refusal::Denied(request::Deny::TooManyArmed))
    );
    // a plain pull is no hold: not capped
    let plain = bot_api::pull(
        &mut inner,
        &hooks,
        api_request(players[2], None, api::Kind::Pull),
    );
    assert!(matches!(plain, Ok(api::Queued::New(3, _))));
}

/// A player with a hold: `/standby` and `/arm` extend it, `/pull` fires a
/// standby once. A repeated `/pull`, or a `/pull` on an armed pull (which
/// pulls by itself), is "already queued", not a second "queued".
#[test]
fn the_api_extends_a_hold_and_fires_a_standby_once() {
    let me = Uuid::from_u128(1);
    let hooks = Webhooks::default();
    let mut inner = api_inner(me);
    let ask =
        |inner: &mut Inner, label, kind| bot_api::pull(inner, &hooks, api_request(me, label, kind));
    // the answer to an arm or a standby isn't waited for (202): dropped
    assert!(matches!(
        ask(&mut inner, None, api::Kind::Standby),
        Ok(api::Queued::New(1, _))
    ));
    let extended = ask(&mut inner, None, api::Kind::Standby);
    assert!(
        matches!(extended, Ok(api::Queued::Extended(s)) if s == ARM_WINDOW.as_secs()),
        "not a second job"
    );
    assert_eq!(inner.queue.len(), 1);
    // a label that names nothing is a 404 here too, not a fired standby
    let missing = ask(&mut inner, Some("bsae"), api::Kind::Pull);
    assert_eq!(missing.err(), Some(Refusal::NoChamber));
    // another chamber's label: one job per player
    let other = ask(&mut inner, Some("base"), api::Kind::Pull);
    assert_eq!(other.err(), Some(ALREADY_QUEUED));
    let hold = inner.queue.last().unwrap().hold.clone().unwrap();
    assert!(!hold.get().fire);
    // `/pull` fires it; while that request waits, a second one is refused
    let fired = ask(&mut inner, None, api::Kind::Pull);
    assert!(matches!(fired, Ok(api::Queued::Fired(1, _))));
    assert!(hold.get().fire);
    assert_eq!(
        ask(&mut inner, None, api::Kind::Pull).err(),
        Some(ALREADY_QUEUED)
    );
    // `/pull?wait=0` again after the first answer went: still not "queued"
    drop(fired);
    assert_eq!(
        ask(&mut inner, None, api::Kind::Pull).err(),
        Some(ALREADY_QUEUED)
    );
    // an armed pull pulls by itself: nothing for `/pull` to fire
    let mut inner = api_inner(me);
    assert!(ask(&mut inner, None, api::Kind::Arm).is_ok());
    assert_eq!(
        ask(&mut inner, None, api::Kind::Pull).err(),
        Some(ALREADY_QUEUED)
    );
    assert!(
        !inner
            .queue
            .last()
            .unwrap()
            .hold
            .as_ref()
            .unwrap()
            .get()
            .fire
    );
    // the running job's hold is found too, at place 1
    let mut inner = api_inner(me);
    let hold = Hold::new(std::time::Instant::now(), ARM_WINDOW, true);
    inner.busy = true;
    inner.running_job = Some(Job {
        hold: Some(hold.clone()),
        uuid: me,
        ..job(1)
    });
    let fired = bot_api::held(
        &mut inner,
        me,
        None,
        api::Kind::Pull,
        (BlockPos::default(), None),
        std::time::Instant::now(),
    );
    assert!(matches!(fired, Some(Ok(api::Queued::Fired(1, _)))));
    // once it clicks there is nothing left to hold
    assert!(hold.start_clicking());
    let at = (BlockPos::default(), None);
    let now = std::time::Instant::now();
    assert!(bot_api::held(&mut inner, me, None, api::Kind::Arm, at, now).is_none());
}

/// `/cancel` ends a hold that is queued (reported at once, as the job
/// would have) or running (the job sees it); a plain pull can't be
/// cancelled.
#[test]
fn the_api_cancels_holds_only() {
    let me = Uuid::from_u128(1);
    let hooks = Webhooks::default();
    let mut inner = api_inner(me);
    assert!(
        !bot_api::cancel(&mut inner, &hooks, me),
        "nothing to cancel"
    );
    let plain = bot_api::pull(&mut inner, &hooks, api_request(me, None, api::Kind::Pull));
    assert!(!bot_api::cancel(&mut inner, &hooks, me), "a plain pull");
    assert_eq!(inner.queue.len(), 1);
    drop(plain);
    // a queued arm allocates no waiter, and cancelling updates its state
    let mut inner = api_inner(me);
    let arm = bot_api::pull(&mut inner, &hooks, api_request(me, None, api::Kind::Arm));
    assert!(matches!(arm, Ok(api::Queued::New(1, None))));
    assert!(!inner.waiters.contains_key(&me));
    assert!(bot_api::cancel(&mut inner, &hooks, me));
    assert!(inner.queue.is_empty());
    let state = &inner.pull_states[&me];
    assert_eq!(
        (state.state, state.reason),
        ("failed", Some(pull::Reason::Cancelled))
    );
    assert!(!bot_api::cancel(&mut inner, &hooks, me), "only once");
    // a standby fired into a waiting pull notifies its waiter when cancelled
    let mut inner = api_inner(me);
    assert!(matches!(
        bot_api::pull(
            &mut inner,
            &hooks,
            api_request(me, None, api::Kind::Standby)
        ),
        Ok(api::Queued::New(1, None))
    ));
    let fired = bot_api::pull(&mut inner, &hooks, api_request(me, None, api::Kind::Pull));
    let Ok(api::Queued::Fired(_, mut answer)) = fired else {
        panic!("not fired");
    };
    assert!(bot_api::cancel(&mut inner, &hooks, me));
    let cancelled = Outcome::Failed(pull::Reason::Cancelled);
    assert_eq!(
        answer.try_recv(),
        Ok(cancelled),
        "the waiting caller is told"
    );
    // a running standby: the job is told through its hold
    let hold = Hold::new(std::time::Instant::now(), ARM_WINDOW, true);
    inner.running_job = Some(Job {
        hold: Some(hold.clone()),
        uuid: me,
        ..job(1)
    });
    assert!(bot_api::cancel(&mut inner, &hooks, me));
    assert!(hold.get().cancelled);
    assert!(!bot_api::cancel(&mut inner, &hooks, me));
    // someone else's request changes nothing
    assert!(!bot_api::cancel(&mut inner, &hooks, Uuid::from_u128(2)));
}

#[test]
fn a_players_status_follows_their_pull() {
    let me = Uuid::from_u128(1);
    let hooks = Webhooks::default();
    let mut inner = api_inner(me);
    let status = bot_api::status(&inner, me, true, false);
    assert_eq!(status["connected"], true);
    assert_eq!(status["attached"], false);
    assert_eq!(status["in_queue"], false);
    assert_eq!(status["pull"], Value::Null);
    assert_eq!(status["last_failure"], Value::Null);
    let queued = bot_api::pull(
        &mut inner,
        &hooks,
        api_request(me, Some("base"), api::Kind::Pull),
    );
    let status = bot_api::status(&inner, me, true, true);
    assert_eq!(status["attached"], true);
    assert_eq!(status["in_queue"], true);
    assert_eq!(status["queue_len"], 1);
    assert_eq!(status["pull"]["state"], "queued");
    assert_eq!(status["pull"]["kind"], "pull");
    assert_eq!(status["pull"]["label"], "base");
    // someone else sees the queue's length, not this pull
    let other = bot_api::status(&inner, Uuid::from_u128(2), true, false);
    assert_eq!(
        (&other["in_queue"], &other["queue_len"]),
        (&json!(false), &json!(1))
    );
    assert_eq!(other["pull"], Value::Null);
    // the job runs, then fails
    let job = inner.queue.pop().unwrap();
    inner.running_job = Some(job.clone());
    assert_eq!(bot_api::status(&inner, me, true, false)["in_queue"], true);
    inner.running_job = None;
    let failed = Outcome::Failed(pull::Reason::Flipped);
    job::conclude(&hooks, &mut inner, &job, failed, None);
    let status = bot_api::status(&inner, me, false, false);
    assert_eq!(status["connected"], false);
    assert_eq!(status["in_queue"], false);
    assert_eq!(status["last_failure"], "flipped");
    assert_eq!(status["last_failure_message"], failed.text());
    assert_eq!(status["pull"]["state"], "failed");
    assert_eq!(status["pull"]["reason"], "flipped");
    drop(queued);
}

#[test]
fn the_admins_status_shows_the_bot_and_its_state() {
    let me = Uuid::from_u128(1);
    let hooks = Webhooks::default();
    let now = std::time::Instant::now();
    let mut inner = api_inner(me);
    // offline: nothing of the bot itself
    let status = bot_api::admin_status(&mut inner, BotView::default(), |_| None, now);
    assert_eq!(status["admin"], true);
    assert_eq!(status["connected"], false);
    for key in [
        "username", "pearls", "food", "health", "hunger", "position", "home",
    ] {
        assert_eq!(status[key], Value::Null, "{key}");
    }
    assert_eq!(status["chambers"], 2);
    assert_eq!(status["server_queue"], Value::Null);
    assert_eq!(status["last_pull"], Value::Null);
    assert_eq!(
        (&status["pulls_done"], &status["pulls_failed"]),
        (&json!(0), &json!(0))
    );
    // online, in the server's queue, a job running, one pull done
    inner.session.connected(now);
    inner.session.on_text("Position in queue: 5", now);
    inner.home = Some(HomeSpot {
        pos: config::HomePos::new(1.25, 64.5, 2.75),
        dimension: "minecraft:overworld".into(),
    });
    let done = job(7);
    job::conclude(&hooks, &mut inner, &done, Outcome::Pulled, None);
    inner.busy = true;
    inner.running_job = Some(Job { uuid: me, ..job(1) });
    let view = || BotView {
        connected: true,
        attached: true,
        username: Some("Bot".into()),
        position: Some(BlockPos::new(3, 64, 4)),
        pearls: Some(16),
        food: Some(5),
        health: Some(20.0),
        hunger: Some(18),
    };
    let name_of = |u: Uuid| (u == me).then(|| "Alice".to_owned());
    let status = bot_api::admin_status(&mut inner, view(), name_of, now);
    assert_eq!(status["username"], "Bot");
    assert_eq!(status["attached"], true);
    assert_eq!(status["busy"], true);
    assert_eq!(status["running"], "Alice");
    assert_eq!(status["server_queue"]["position"], 5);
    assert_eq!(status["queue_server"], true);
    assert_eq!(
        (&status["pearls"], &status["food"]),
        (&json!(16), &json!(5))
    );
    assert_eq!(status["hunger"], 18);
    assert_eq!(status["position"], json!(BlockPos::new(3, 64, 4)));
    assert_eq!(status["home"], json!([1.25, 64.5, 2.75]));
    assert_eq!(status["home_dimension"], "minecraft:overworld");
    assert_eq!(status["last_pull"]["player"], "p7");
    assert_eq!(status["last_pull"]["result"], "pulled");
    assert_eq!(status["last_pull"]["reason"], Value::Null);
    assert_eq!(status["pulls_done"], 1);
    // a running player who left the tab list is shown by UUID
    let status = bot_api::admin_status(&mut inner, view(), |_| None, now);
    assert_eq!(status["running"], me.to_string());
}

/// A disconnect fails the plain pulls still in the queue (their callers
/// are told now, not after the rejoin) and drops the chat held for the old
/// connection. Armed pulls and standbys stay.
#[test]
fn a_disconnect_fails_queued_pulls_and_keeps_holds() {
    let hooks = Webhooks::default();
    let mut inner = Inner {
        queue: Queue::new(8),
        ..Default::default()
    };
    let hold = Hold::new(std::time::Instant::now(), ARM_WINDOW, false);
    inner.queue.push(job(1)).unwrap();
    inner
        .queue
        .push(Job {
            hold: Some(hold),
            ..job(2)
        })
        .unwrap();
    inner.queue.push(job(3)).unwrap();
    let (tx, mut answer) = oneshot::channel();
    inner.waiters.insert(Uuid::from_u128(1), tx);
    // two lines held for the old connection (a person was attached)
    assert_eq!(inner.outbox.send(true, 5, "/msg p1 on my way".into()), None);
    assert_eq!(inner.outbox.send(true, 5, "/msg p3 queued".into()), None);

    job::drop_stale_on_disconnect(&hooks, &mut inner);

    let left: Vec<Uuid> = std::iter::from_fn(|| inner.queue.pop())
        .map(|j| j.uuid)
        .collect();
    assert_eq!(left, [Uuid::from_u128(2)], "only the armed pull stays");
    let lost = Outcome::Failed(pull::Reason::Disconnected);
    assert_eq!(answer.try_recv(), Ok(lost));
    for player in [1, 3].map(Uuid::from_u128) {
        let state = &inner.pull_states[&player];
        assert_eq!(state.state, "failed");
        assert_eq!(state.reason, Some(pull::Reason::Disconnected));
        assert_eq!(inner.last_failure[&player], pull::Reason::Disconnected);
    }
    assert_eq!(inner.pulls, (0, 2));
    assert!(!inner.pull_states.contains_key(&Uuid::from_u128(2)));
    assert_eq!(
        inner.outbox.release(false, 10_000),
        None,
        "old chat is gone"
    );
    // and the next line isn't held back by the old connection's pacing
    assert!(inner.outbox.send(false, 10_000, "hi".into()).is_some());
}

/// The wait before the next restock trip is set when a trip ends, from
/// the failures counted then: a failed trip doubles it, a trip an attach
/// or a pull cut short isn't the barrel's fault and comes again soon.
#[test]
fn restock_waits_follow_the_trip_that_just_ended() {
    let s = Duration::from_secs;
    let every = s(60);
    assert_eq!(restock_backoff(Some(true), 5, every), (0, every));
    // failures in a row: 2, 4, 8 minutes ... capped at an hour
    assert_eq!(restock_backoff(Some(false), 0, every), (1, s(120)));
    assert_eq!(restock_backoff(Some(false), 1, every), (2, s(240)));
    assert_eq!(
        restock_backoff(Some(false), 9, every),
        (10, RESTOCK_WAIT_MAX)
    );
    assert_eq!(
        restock_backoff(Some(false), u32::MAX, every),
        (u32::MAX, RESTOCK_WAIT_MAX)
    );
    // cut short: not counted, and never the long wait of earlier failures
    assert_eq!(restock_backoff(None, 0, every), (0, RESTOCK_RETRY_SOON));
    assert_eq!(restock_backoff(None, 9, every), (9, RESTOCK_RETRY_SOON));
    assert_eq!(
        restock_backoff(None, 9, s(10)),
        (9, s(10)),
        "a short interval"
    );
}

/// Home is only walked to from its own dimension.
#[test]
fn home_is_only_home_in_its_dimension() {
    let mut inner = Inner::default();
    assert_eq!(
        inner.home_in(Some("minecraft:overworld")),
        None,
        "no home yet"
    );
    let pos = config::HomePos::new(5.85, 64.0, 5.15);
    inner.home = Some(HomeSpot {
        pos,
        dimension: "minecraft:overworld".into(),
    });
    assert_eq!(inner.home_in(Some("minecraft:overworld")), Some(pos));
    assert_eq!(inner.home_in(Some("minecraft:the_nether")), None);
    assert_eq!(inner.home_in(None), None, "in no world");
    // settled where chambers have no dimension on file: the overworld
    let mut inner = Inner::default();
    inner.registry.upsert(chamber_of(Uuid::nil(), 0, None));
    settle_home(&mut inner, None, pos, None);
    assert_eq!(inner.home_in(Some(registry::DEFAULT_DIMENSION)), Some(pos));
}

#[test]
fn the_command_line_takes_one_config_and_one_flag() {
    let parse = |args: &[&str]| parse_args(args.iter().map(|a| a.to_string()));
    assert_eq!(parse(&[]), Some(Args::default()));
    let config = Some("bot.json".to_owned());
    assert_eq!(
        parse(&["bot.json"]),
        Some(Args {
            config: config.clone(),
            ..Args::default()
        })
    );
    for args in [["bot.json", "--check"], ["--check", "bot.json"]] {
        let parsed = parse(&args).unwrap();
        assert_eq!(
            (parsed.config.clone(), parsed.check, parsed.login),
            (config.clone(), true, false)
        );
    }
    assert!(parse(&["--login"]).is_some_and(|a| a.login && !a.check && a.config.is_none()));
    // a second config file would be ignored without a word: refused
    assert_eq!(parse(&["bot.json", "other.json"]), None);
    assert_eq!(parse(&["bot.json", "--check", "other.json"]), None);
    assert_eq!(parse(&["--check", "--login"]), None);
    assert_eq!(parse(&["--chekc"]), None);
    assert_eq!(parse(&["-h"]), None);
    assert_eq!(parse(&["-check"]), None);
}

/// The icon is asked for until the bot's skin is known, then never again;
/// after `ICON_TRIES` the default head is taken.
#[test]
fn the_icon_is_tried_until_it_is_set() {
    let mut icon = IconRequest::default();
    for _ in 1..ICON_TRIES {
        assert_eq!(icon.next(), Some(false), "the skin may still come");
    }
    assert_eq!(icon.next(), Some(true), "the last try");
    icon.done = true;
    assert_eq!(icon.next(), None);
    // set at the first spawn: no more tries
    let mut icon = IconRequest::default();
    assert_eq!(icon.next(), Some(false));
    icon.done = true;
    assert_eq!(icon.next(), None);
}

#[test]
fn chat_is_only_kept_for_the_admin_console() {
    let mut cfg = Config::default();
    assert!(!admin_console(&cfg), "the API is off");
    cfg.api.enabled = true;
    assert!(!admin_console(&cfg), "no admin password: no console");
    cfg.api.admin_password = "a-long-admin-password".into();
    assert!(admin_console(&cfg));
}

#[test]
fn only_the_game_counts_not_the_queue_nor_offline() {
    let mut inner = Inner::default();
    let now = std::time::Instant::now();
    assert!(!inner.in_game(), "offline");
    inner.session.connected(now);
    assert!(inner.in_game());
    inner.session.on_text("Position in queue: 5", now);
    assert!(!inner.in_game(), "queued");
    // the old world's queue ends with the world, or at a plain tab header
    inner.session.leave_queue();
    assert!(inner.in_game());
    inner.session.disconnected();
    assert!(!inner.in_game(), "offline again");
}

#[test]
fn a_puller_owns_a_chamber_or_is_being_or_was_just_pulled() {
    let (ann, bob, cy, dee) = (
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        Uuid::from_u128(3),
        Uuid::from_u128(4),
    );
    let mut inner = Inner::default();
    assert!(![ann, bob, cy, dee].iter().any(|u| inner.pulls(*u)));
    inner.registry.chambers.push(chamber_of(ann, 1, None));
    inner.running_job = Some(Job {
        uuid: bob,
        ..job(2)
    });
    // their only chamber went with the pull, the lockout holds
    inner.last_done.insert(cy, std::time::Instant::now());
    assert!(inner.pulls(ann) && inner.pulls(bob) && inner.pulls(cy));
    assert!(!inner.pulls(dee), "a stranger");
    let long_ago = std::time::Instant::now() - PULL_LOCKOUT * 2;
    inner.last_done.insert(cy, long_ago);
    assert!(!inner.pulls(cy));
}

#[test]
fn players_without_a_tab_entry_wait_a_moment_then_are_dropped() {
    let (ann, bob) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let t = std::time::Instant::now();
    let seen = |id: i32, uuid| Seen {
        id,
        uuid,
        position: BlockPos::new(0, 64, 0),
    };
    let mut inner = Inner::default();
    for (id, uuid) in [(1, ann), (2, bob)] {
        inner.pending_players.push(PendingPlayer {
            seen: seen(id, uuid),
            since: t,
        });
    }
    // nobody is named yet: both stay
    let named = inner.take_named(t + Duration::from_secs(1), |_| None);
    assert!(named.is_empty() && inner.pending_players.len() == 2);
    assert!(inner.players_live(), "removals must reach them");
    // the tab list names Ann
    let named = inner.take_named(t + Duration::from_secs(2), |u| {
        (u == ann).then(|| "Ann".to_owned())
    });
    assert_eq!(named.len(), 1);
    assert_eq!((named[0].0.id, named[0].1.as_str()), (1, "Ann"));
    // Bob never is: dropped
    let named = inner.take_named(t + PLAYER_RETRY, |_| None);
    assert!(named.is_empty() && inner.pending_players.is_empty());
    assert!(!inner.players_live());
}

#[test]
fn a_new_world_forgets_who_was_waited_for_and_who_was_in_view() {
    let t = std::time::Instant::now();
    let mut inner = Inner::default();
    let c = config::Config::default().visual_range;
    inner
        .visual
        .add((1, Uuid::from_u128(1), "Ann"), false, &c, t);
    inner.pending_players.push(PendingPlayer {
        seen: Seen {
            id: 2,
            uuid: Uuid::from_u128(2),
            position: BlockPos::new(0, 64, 0),
        },
        since: t,
    });
    assert!(inner.players_live());
    inner.forget_players();
    assert!(!inner.players_live());
}

#[test]
fn the_queue_is_read_when_something_needs_it() {
    let mut cfg = config::Config::default();
    assert!(!cfg.reads_queue());
    cfg.visual_range.enabled = true;
    assert!(cfg.reads_queue());
    cfg.visual_range.enabled = false;
    cfg.auto_disconnect.enabled = true;
    assert!(cfg.reads_queue(), "the autolog must not fire in the queue");
    cfg.auto_disconnect.enabled = false;
    cfg.api.enabled = true;
    assert!(cfg.reads_queue());
}

#[test]
fn kill_aura_leaves_alone_everyone_the_bot_protects() {
    use crate::config::Config;
    let id = Uuid::from_u128;
    let cfg = Config::parse(
        &json!({
            "friends": ["Friend", id(2).to_string()],
            "ignore": ["Ignored"],
            "whitelist": [id(7).to_string()],
            "attach": {"bind": "127.0.0.1:25570", "allow": [id(3).to_string()]},
        })
        .to_string(),
    )
    .unwrap();
    let mut inner = Inner {
        queue: Queue::new(4),
        ..Default::default()
    };
    inner.attach_allow = [id(3)].into();
    // an owner by the station file, who is on no list
    inner.station.owners = Some(vec![id(4)]);
    // someone just pulled
    inner.last_done.insert(id(5), std::time::Instant::now());
    // someone waiting for a pull
    inner
        .queue
        .push(Job {
            player: "Waiting".into(),
            uuid: id(6),
            trapdoor: BlockPos::new(0, 65, 0),
            pearl_uuid: Uuid::nil(),
            label: None,
            hold: None,
            from_public: false,
        })
        .unwrap();
    for (uuid, name) in [
        (id(1), "friend"),
        (id(2), "ByUuid"),
        (id(9), "ignored"),
        (id(3), "Pilot"),
        (id(4), "Owner"),
        (id(5), "JustPulled"),
        (id(6), "Waiting"),
        (id(7), "Whitelisted"),
    ] {
        assert!(protects(&inner, &cfg, uuid, name), "{name}");
    }
    assert!(!protects(&inner, &cfg, id(8), "Stranger"));
}

#[test]
fn a_microsoft_account_is_not_in_the_logs() {
    let microsoft = Config {
        account: "me@example.com".into(),
        auth: AuthMode::Microsoft,
        ..Config::default()
    };
    assert!(!account_label(&microsoft).contains('@'));
    let offline = Config {
        account: "Bot".into(),
        ..Config::default()
    };
    assert_eq!(account_label(&offline), "Bot");
}

#[test]
fn a_panicking_save_still_ends_the_write() {
    let inner = Arc::new(Mutex::new(Inner::default()));
    let guard = |inner: &Arc<Mutex<Inner>>| {
        inner.lock().saving = true;
        SaveGuard::new(inner.clone())
    };
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_save(guard(&inner), || panic!("disk"))
    }));
    assert!(r.is_err());
    assert!(!inner.lock().saving);
    assert!(
        inner.lock().registry.take_save().unwrap().is_some(),
        "dirty again"
    );
    assert!(run_save(guard(&inner), || Ok(())));
    assert!(!inner.lock().saving);
    assert!(!run_save(guard(&inner), || Err(std::io::Error::other("x"))));
    assert!(!inner.lock().saving);
}

/// A panic between taking the save and writing it, with the state locked
/// (as in `on_tick`), ends the write without a deadlock.
#[test]
fn a_panic_before_the_write_ends_the_save() {
    let inner = Arc::new(Mutex::new(Inner::default()));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _save: Option<SaveGuard>;
        let mut locked = inner.lock();
        locked.saving = true;
        _save = Some(SaveGuard::new(inner.clone()));
        panic!("tick");
    }));
    assert!(r.is_err());
    assert!(!inner.lock().saving);
    assert!(inner.lock().registry.take_save().unwrap().is_some());
}

#[test]
fn sign_in_failures_retry_unless_the_auth_is_bad() {
    use azalea::auth::{AuthError, http::BadResponse};
    use azalea::auth::{GetProfileError, MinecraftAuthError};
    let profile = |status| {
        eyre::Report::new(AuthError::GetMinecraftProfile(GetProfileError::Response(
            BadResponse::Status {
                status,
                body: String::new(),
            },
        )))
    };
    assert_eq!(sign_in_failure(&profile(429)), Failure::RateLimited);
    assert_eq!(sign_in_failure(&profile(503)), Failure::Transient);
    assert_eq!(sign_in_failure(&profile(404)), Failure::Permanent);
    let owns = eyre::Report::new(AuthError::DoesNotOwnGame);
    assert_eq!(sign_in_failure(&owns), Failure::Permanent);
    let revoked =
        AuthError::RefreshMicrosoftAuthToken(azalea::auth::RefreshMicrosoftAuthTokenError::OAuth {
            status: 400,
            error: "invalid_grant".into(),
            body: String::new(),
        });
    assert_eq!(
        sign_in_failure(&eyre::Report::new(revoked)),
        Failure::Permanent
    );
    let unauthorized = AuthError::GetMinecraftAuthToken(MinecraftAuthError::Status {
        status: 401,
        body: String::new(),
    });
    assert_eq!(
        sign_in_failure(&eyre::Report::new(unauthorized)),
        Failure::Permanent
    );
    assert_eq!(
        sign_in_failure(&eyre::eyre!("HTTP 429: slow")),
        Failure::RateLimited
    );
    assert_eq!(
        sign_in_failure(&eyre::eyre!("disk full")),
        Failure::Permanent
    );
}

#[test]
fn the_start_delay_is_fixed_per_account_and_spread() {
    let names: Vec<String> = (0..8).map(|i| format!("bot{i}@example.com")).collect();
    let delays: Vec<_> = names.iter().map(|n| start_delay(n)).collect();
    assert!(delays.iter().all(|d| *d < Duration::from_secs(30)));
    assert_eq!(
        delays,
        names.iter().map(|n| start_delay(n)).collect::<Vec<_>>()
    );
    let mut sorted = delays.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 8, "{delays:?}");
}

#[test]
fn a_world_is_compared_with_a_dimension_text_in_place() {
    let id = azalea::registry::identifier::Identifier::new("minecraft:the_nether");
    assert!(same_dimension(&id, "minecraft:the_nether"));
    assert!(same_dimension(&id, "the_nether"));
    assert!(!same_dimension(&id, "minecraft:overworld"));
    assert!(!same_dimension(&id, "other:the_nether"));
}

#[test]
fn only_some_settings_read_the_queue_in_the_game() {
    let reads = |j: &str| Config::parse(j).unwrap().reads_queue_in_game();
    assert!(!reads("{}"));
    assert!(!reads(r#"{"attach": {"bind": "127.0.0.1:25570"}}"#));
    assert!(reads(r#"{"queue_warning": [10]}"#));
    assert!(reads(r#"{"stalk": ["Steve"]}"#));
    assert!(reads(r#"{"session_limit": {"minutes": 60}}"#));
}

#[test]
fn needs_sign_in_is_never_retried_and_login_never_retries() {
    use azalea::auth::AuthError;
    let needs = eyre::Report::new(AuthError::NeedsSignIn);
    assert_eq!(sign_in_failure(&needs), Failure::Permanent);
    assert_eq!(sign_in_retry(&needs, false), None);
    let busy = eyre::eyre!("HTTP 429: slow");
    assert_eq!(sign_in_retry(&busy, false), Some(Failure::RateLimited));
    assert_eq!(sign_in_retry(&busy, true), None);
    assert_eq!(sign_in_retry(&needs, true), None);
}

#[tokio::test]
async fn the_pre_start_sleeps_end_on_sigterm() {
    assert!(!sleep_or_stop(Duration::from_millis(10)).await);
    let sleeper = tokio::spawn(sleep_or_stop(Duration::from_secs(600)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pid = std::process::id().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let stopped = tokio::time::timeout(Duration::from_secs(5), sleeper)
        .await
        .expect("woke up")
        .unwrap();
    assert!(stopped);
}

#[test]
fn an_arrival_check_cut_short_saw_nothing() {
    assert!(crate::job::arrival_seen(Some(true)));
    assert!(!crate::job::arrival_seen(Some(false)));
    assert!(!crate::job::arrival_seen(None), "an attach cut it short");
}

#[test]
fn only_a_silent_connection_in_the_game_is_dead() {
    let long = crate::packets::PACKET_SILENCE;
    assert!(connection_dead(true, long));
    assert!(!connection_dead(true, long - Duration::from_secs(1)));
    assert!(!connection_dead(false, long * 10), "not in the game yet");
}

#[test]
fn coordinates_are_left_out_of_the_log_unless_asked() {
    use crate::config::{Config, Live, at};
    let live = Live::new(Config::default());
    assert_eq!(at(BlockPos::new(1, 2, 3)), "");
    live.set(Arc::new(Config {
        log_coords: true,
        ..Config::default()
    }));
    assert!(at(BlockPos::new(1, 2, 3)).contains('1'));
    live.set(Arc::new(Config::default()));
    assert_eq!(at(BlockPos::new(1, 2, 3)), "");
}

#[test]
fn sign_in_failures_are_told_apart() {
    use crate::renew::{Cause, classify};
    assert_eq!(classify("whatever", true), Some(Cause::RateLimited));
    assert_eq!(
        classify("Couldn't refresh access token: Minecraft answered HTTP 429: x", false),
        Some(Cause::RateLimited)
    );
    assert_eq!(
        classify(
            "Couldn't refresh access token: A new interactive sign-in is needed, and that is turned off",
            false
        ),
        Some(Cause::Permanent)
    );
    assert_eq!(
        classify("Couldn't refresh access token: Microsoft answered HTTP 400 (invalid_grant): x", false),
        Some(Cause::Permanent)
    );
    assert_eq!(
        classify("Couldn't refresh access token: Http error: timeout", false),
        Some(Cause::Transient)
    );
    assert_eq!(
        classify("Couldn't refresh access token: HTTP 401 Unauthorized", false),
        Some(Cause::Permanent)
    );
    assert_eq!(
        classify("Couldn't refresh access token: HTTP 404 Not Found", false),
        Some(Cause::Permanent)
    );
    // without refresh prefix, 401/404 aren't classified as sign-in failures
    assert_eq!(classify("HTTP 401 from proxy", false), None);
    assert_eq!(classify("HTTP 404", false), None);
    // summary never echoes raw HTTP bodies
    assert!(!crate::renew::failure_summary(azalea::auth::AuthFailure::Permanent).contains("token"));
    assert!(!crate::renew::failure_summary(azalea::auth::AuthFailure::Transient).contains("http"));
    assert!(crate::renew::failure_summary(azalea::auth::AuthFailure::RateLimited).contains("429"));
    // not about the sign-in: the usual reconnect wait
    assert_eq!(classify("Authenticating took longer than 30s", false), None);
}

#[test]
fn sign_in_waits_double_to_an_hour() {
    use crate::renew::{Cause, WAIT, WAIT_MAX, next_wait};
    let mut w = None;
    let mut waits = Vec::new();
    for _ in 0..6 {
        let n = next_wait(Cause::RateLimited, w);
        waits.push(n.as_secs() / 60);
        w = Some(n);
    }
    assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
    assert_eq!(next_wait(Cause::Transient, None), WAIT);
    assert_eq!(next_wait(Cause::Permanent, None), WAIT_MAX);
    assert_eq!(next_wait(Cause::Permanent, Some(WAIT)), WAIT_MAX);
}

#[test]
fn sign_in_rejoin_waits_and_resets() {
    use crate::renew::{AuthWatch, rejoin_text, Cause};
    let w = AuthWatch::default();
    // a disconnect that wasn't about the sign-in
    assert!(w.rejoin().is_none());
    let mins = |w: &AuthWatch| w.rejoin().map(|(d, _)| d.as_secs() / 60);
    for want in [5, 10, 20] {
        w.failed(Cause::RateLimited);
        assert_eq!(mins(&w), Some(want));
    }
    // used once: the next plain disconnect isn't a sign-in one
    assert_eq!(mins(&w), None);
    w.logged_in();
    w.failed(Cause::RateLimited);
    assert_eq!(mins(&w), Some(5));
    assert!(rejoin_text(Cause::RateLimited, Duration::from_secs(300)).contains("--login"));
}

#[test]
fn token_is_renewed_three_hours_before_it_expires() {
    use crate::renew::{CHECK_EVERY, first_check, renew_due};
    let now = 1_000_000;
    assert!(renew_due(now - 1, now));
    assert!(renew_due(now + 3 * 3600, now));
    assert!(!renew_due(now + 3 * 3600 + 1, now));
    assert!(first_check("a@b.c") < CHECK_EVERY);
    assert_ne!(first_check("a@b.c"), first_check("d@e.f"));
}

#[test]
fn is_server_line_rejects_spoofed_overlay_and_mid_line_text() {
    use azalea::{
        FormattedText,
        client_chat::ChatPacket,
        protocol::packets::game::ClientboundSystemChat,
    };
    let sys = |s: &str, overlay: bool| {
        ChatPacket::System(
            ClientboundSystemChat {
                content: FormattedText::from(s),
                overlay,
            }
            .into(),
        )
    };
    assert_eq!(
        is_server_line(&sys("Position in queue: 12", false), "Position in queue: 12"),
        Some(Some(12))
    );
    assert_eq!(
        is_server_line(
            &sys("§6§lPosition in queue: 4", false),
            "§6§lPosition in queue: 4"
        ),
        Some(Some(4))
    );
    assert_eq!(
        is_server_line(
            &sys("Connected to the server", false),
            "Connected to the server"
        ),
        Some(None)
    );
    assert_eq!(
        is_server_line(&sys("Position in queue: 3", true), "Position in queue: 3"),
        None,
        "overlay ignored"
    );
    assert_eq!(
        is_server_line(
            &sys("<Alice> Position in queue: 1", false),
            "<Alice> Position in queue: 1"
        ),
        None,
        "player prefix ignored"
    );
    assert_eq!(
        is_server_line(
            &sys("MOTD: Position in queue: 1", false),
            "MOTD: Position in queue: 1"
        ),
        None,
        "mid-line queue spoof ignored"
    );
    assert_eq!(
        is_server_line(
            &sys("Notice: Connected to the server soon", false),
            "Notice: Connected to the server soon"
        ),
        None,
        "mid-line connected spoof ignored"
    );
    assert_eq!(
        is_server_line(
            &sys("2b2t is full\n§6Position in queue: 5", false),
            "2b2t is full\n§6Position in queue: 5"
        ),
        Some(Some(5)),
        "multi-line queue banner recognized"
    );
}

#[test]
fn dispatch_chat_covers_commands_lockout_holds_replies_and_priorities() {
    let hooks = Webhooks::default();
    let from = BlockPos::new(0, 64, 0);
    let dim = Some(registry::DEFAULT_DIMENSION);
    let alice = Uuid::from_u128(10);
    let bob = Uuid::from_u128(11);
    let now = std::time::Instant::now();

    let mut cfg = Config::default();
    cfg.chat.unknown_label = chat::UnknownLabel::Refuse;
    let mut inner = Inner::default();
    inner.base_name = Some("home".to_owned());
    inner.queue = Queue::new(cfg.queue_cap);
    inner.replies = Replies::new(Duration::from_secs(60));
    inner.registry.upsert(chamber_of(alice, 1, None));

    // public chat with 0 pearls is completely silent
    assert_eq!(
        dispatch_chat(
            &mut inner,
            &cfg,
            &hooks,
            false,
            (bob, "Bob"),
            Command::Pull(None),
            true,
            from,
            dim,
            now
        ),
        None
    );

    // public unnamed pull is ignored
    assert_eq!(
        dispatch_chat(
            &mut inner,
            &cfg,
            &hooks,
            false,
            (alice, "Alice"),
            Command::Pull(None),
            true,
            from,
            dim,
            now
        ),
        None
    );

    // public pull with base_name resolves to nearest chamber
    let sent = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Pull(Some("home".to_owned())),
        true,
        from,
        dim,
        now,
    );
    assert!(sent.is_some());
    assert_eq!(inner.queue.len(), 1);
    inner.queue = Queue::new(cfg.queue_cap);

    // PULL_LOCKOUT blocks immediate repeat pull
    inner.last_done.insert(alice, now);
    assert_eq!(
        dispatch_chat(
            &mut inner,
            &cfg,
            &hooks,
            false,
            (alice, "Alice"),
            Command::Pull(None),
            false,
            from,
            dim,
            now + Duration::from_secs(1)
        ),
        None
    );
    inner.last_done.clear();

    // Label command names Alice's chamber
    inner.tick += 200;
    let labelled = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Label("main".to_owned()),
        false,
        from,
        dim,
        now + Duration::from_secs(120),
    );
    assert!(labelled.is_some());
    assert_eq!(inner.registry.chambers[0].label.as_deref(), Some("main"));

    // UnknownLabel::Refuse refuses unknown label; Nearest queues nearest
    inner.tick += 200;
    let refused = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Pull(Some("missing".to_owned())),
        false,
        from,
        dim,
        now + Duration::from_secs(121),
    );
    assert!(refused.is_some());
    assert!(inner.queue.is_empty());

    let mut cfg_nearest = Config::default();
    cfg_nearest.chat.unknown_label = chat::UnknownLabel::Nearest;
    inner.tick += 200;
    let queued = dispatch_chat(
        &mut inner,
        &cfg_nearest,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Pull(Some("missing".to_owned())),
        false,
        from,
        dim,
        now + Duration::from_secs(122),
    );
    assert!(queued.is_some());
    assert_eq!(inner.queue.len(), 1);

    // Attached pilot causes refusal (Busy)
    inner.queue = Queue::new(cfg.queue_cap);
    inner.replies = Replies::new(Duration::from_secs(0));
    let busy = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        true,
        (alice, "Alice"),
        Command::Pull(None),
        false,
        from,
        dim,
        now + Duration::from_secs(200),
    );
    // Outbox holds replies while attached instead of sending immediately
    assert!(busy.is_none());
    assert!(inner.outbox.release(false, inner.tick + 100).is_some());

    // Standby hold fires when player sends matching pull
    inner.tick += 200;
    let hold = Hold::new(now, Duration::from_secs(600), true);
    let job = request_pull(
        &inner.registry,
        &mut inner.queue,
        (alice, "Alice".to_owned()),
        (Some("main"), chat::UnknownLabel::Refuse),
        (from, dim),
        Some(hold.clone()),
        false,
    );
    assert!(job.is_ok());
    let fired = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Pull(Some("main".to_owned())),
        false,
        from,
        dim,
        now + Duration::from_secs(201),
    );
    assert!(fired.is_some());
    assert!(hold.get().fire, "standby hold fired");

    // Outbox priority: refusal (PRIO_OUTCOME) still queues even when acks fill low-prio slots
    inner.queue = Queue::new(cfg.queue_cap);
    inner.replies = Replies::new(Duration::from_secs(60));
    inner.tick += 200;
    let r1 = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Pull(Some("missing".to_owned())),
        false,
        from,
        dim,
        now + Duration::from_secs(300),
    );
    assert!(r1.is_some());
    // Immediate repeat refusal is suppressed by Replies cooldown
    let r2 = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Pull(Some("missing".to_owned())),
        false,
        from,
        dim,
        now + Duration::from_secs(301),
    );
    assert!(r2.is_none());

    // Forget removes chamber
    inner.tick += 200;
    let forgot = dispatch_chat(
        &mut inner,
        &cfg,
        &hooks,
        false,
        (alice, "Alice"),
        Command::Forget(Some("main".to_owned())),
        false,
        from,
        dim,
        now + Duration::from_secs(400),
    );
    assert!(forgot.is_some());
    assert!(inner.registry.chambers.is_empty());
}
