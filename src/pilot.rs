//! For the person attached to the bot: `/pp` commands (answered in their
//! chat, never sent to the server) and an overlay that only their client
//! sees: a glowing outline and a floating label on every chamber (whose it
//! is and its label), where the bot stands, and the resupply barrel.

use std::{
    collections::HashSet,
    hash::{Hash, Hasher},
};

use azalea::{
    BlockPos, Client, FormattedText, Vec3,
    block::BlockState,
    core::{delta::QuantizedVelocity, entity_id::MinecraftEntityId, position::Vec3f32},
    entity::{EntityDataItem, EntityDataValue, EntityMetadataItems},
    protocol::packets::game::{
        ClientboundAddEntity, ClientboundGamePacket, ClientboundRemoveEntities,
        ClientboundSetEntityData,
    },
    registry::builtin::{BlockKind, EntityKind},
};
use azalea_attach::AttachPhase;
use uuid::Uuid;

use crate::detect::is_pull_trapdoor;
use crate::pull::Outcome;
use crate::{Inner, State, server_list, supplies, unix_now};

/// The command word: `/pp status`.
pub const PREFIX: &str = "pp";

/// Overlay entity ids: negative, where servers hand out none.
const FIRST_ID: i32 = -0x7EAD_0000;

/// Chamber marks shown at most (the nearest). Each is four packets and the
/// attach queue keeps 4096.
pub const MAX_MARKS: usize = 256;

/// Ticks between two redraws of the overlay.
pub const REDRAW_TICKS: u64 = 10;

/// Trapdoors remembered for the empty marks, at most.
pub const KNOWN_TRAPDOORS_CAP: usize = 1024;

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    /// The options of one command (`help killaura`).
    HelpFor(String),
    Status,
    Chambers,
    Pulls,
    Esp(Option<bool>),
    /// Show (empty) or set the base name; `off` clears it.
    Base(String),
    /// Make where the bot stands (or exact coords) its home.
    Home(Option<crate::config::HomePos>),
    /// Forget every chamber (said twice).
    Reset,
    /// A new station: base name, home here, chambers forgotten (said twice).
    Setup(String),
    /// Who may attach: `add <name>`, `remove <name>`; nothing shows them.
    Whitelist(Vec<String>),
    /// The kill aura's one-line summary.
    Killaura,
    /// Add to (true) or remove from the visual range ignore list.
    VrIgnore(bool, String),
    /// Who is in visual range now.
    VrList,
    /// The friend list: `list`, `add <name>`, `rm <name>`.
    Friend(Vec<String>),
    /// A group of settings (`supplies`), or the groups.
    Settings(String),
    Get(String),
    Set(String, String),
    Unset(String),
    /// A shortcut: this setting to this value (`killaura on`).
    Change(&'static str, String),
    /// Add to, remove from or empty a list setting (`killaura custom add
    /// wolf`).
    ListEdit(&'static str, ListOp, String),
    /// A command said wrong: how to say it.
    Usage(&'static str),
    /// Disconnect (a spectator: stop watching).
    Leave,
    /// A pilot watches and the bot resumes; a spectator on the pilots' list
    /// takes control (`force`: an owner drops the pilot first).
    Swap {
        force: bool,
    },
    /// A pilot watches and the bot resumes.
    Spectate,
    /// Spectators' camera follows the bot (`on`, `off`, or toggled).
    Playercam(Option<bool>),
    /// `list`, `on|off`, `kick <name>`, `whitelist [add|rm <name>]`.
    Spectator(Vec<String>),
    /// Owners: what a pilot who isn't an owner may do.
    ActionLimiter(Vec<String>),
    /// Owners: chat sent to a client that joins.
    ChatHistory(Vec<String>),
    /// Owners, experimental: shift the coordinates clients see.
    CoordObf(Vec<String>),
    /// Who owns the bot: `list`, `add <name>`, `rm <name>`.
    Owner(Vec<String>),
    /// Owners: `list`, `add <url> ...`, `rm <n>`, `<n> <field> <value>`,
    /// `test <n>`.
    Webhook(Vec<String>),
    /// Owners: `add <name> <password>`, `rm <name>`.
    ApiUser(Vec<String>),
    /// Owners: exit so the service manager starts the bot again (said
    /// twice).
    Restart,
    /// Disconnect and rejoin now (`requeue` too: true).
    Reconnect(bool),
    /// Owners: send this as the bot's chat line.
    Say(String),
    Rotate(Rotation),
    /// Respawn if dead.
    RespawnNow,
    /// Owners: drop the pilot, or the named one.
    Kick(Option<String>),
    /// The players online, a page of them.
    Tablist(usize),
    Inventory(Inv),
    /// `ignore [add|rm <name>]`.
    Ignore(Vec<String>),
    /// `stalk [add|rm <name>]`.
    Stalk(Vec<String>),
    /// `queuewarning [add|rm <position>]`.
    QueueWarning(Vec<String>),
    /// `sessionlimit [<minutes>|off|warn add|rm <minutes>]`.
    SessionLimit(Vec<String>),
    /// Owners: `list`, `add timed|interval|event ...`, `rm <n>`.
    Tasks(Vec<String>),
    Unknown(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rotation {
    Both(f32, f32),
    Yaw(f32),
    Pitch(f32),
}

/// `inv` and what it does; slots are numbered as in [`crate::ops::menu_slot`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Inv {
    Show,
    Hold(usize),
    /// Owners.
    Drop(usize),
    Swap(usize, usize),
}

/// Who says a command: the player (none for a task), whether they own the
/// bot and whether they watch instead of drive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Who {
    pub uuid: Option<Uuid>,
    pub owner: bool,
    pub spectator: bool,
}

impl Command {
    /// Whether only an owner may say it.
    pub fn owner_only(&self) -> bool {
        // anyone may read the whitelist
        if let Self::Whitelist(args) = self {
            return !args.is_empty();
        }
        matches!(
            self,
            Self::Webhook(_)
                | Self::ApiUser(_)
                | Self::Restart
                | Self::Say(_)
                | Self::Kick(_)
                | Self::Tasks(_)
                | Self::Inventory(Inv::Drop(_))
                | Self::ActionLimiter(_)
                | Self::ChatHistory(_)
                | Self::CoordObf(_)
        )
    }

    /// Why a task may not run this, if so. Tasks are never given what
    /// moves secrets, owners, access or the bot's own life.
    pub fn task_refusal(&self, event: bool) -> Option<&'static str> {
        use crate::settings::task_may_set;
        let bad_path = |p: &str| !task_may_set(p);
        match self {
            Self::Unknown(_) | Self::Usage(_) => Some("not a bot command"),
            Self::Owner(_)
            | Self::Webhook(_)
            | Self::ApiUser(_)
            | Self::Tasks(_)
            | Self::Restart
            | Self::Reset
            | Self::Setup(_)
            | Self::Whitelist(_)
            | Self::Leave
            | Self::Kick(_)
            | Self::Swap { .. }
            | Self::Spectate
            | Self::Spectator(_)
            | Self::ActionLimiter(_)
            | Self::ChatHistory(_)
            | Self::CoordObf(_)
            | Self::Help
            | Self::HelpFor(_) => Some("a task can't run that"),
            Self::Reconnect(_) if event => Some("an event task can't reconnect: it would loop"),
            Self::Set(p, _) | Self::Unset(p) if bad_path(p) => {
                Some("a task can't change that setting")
            }
            Self::Change(p, _) | Self::ListEdit(p, ..) if bad_path(p) => {
                Some("a task can't change that setting")
            }
            _ => None,
        }
    }

    /// Whether a spectator who isn't an owner may say it: looking, and
    /// giving up the view.
    pub fn spectator_ok(&self) -> bool {
        match self {
            Self::Help
            | Self::HelpFor(_)
            | Self::Status
            | Self::Chambers
            | Self::Pulls
            | Self::VrList
            | Self::Tablist(_)
            | Self::Inventory(Inv::Show)
            | Self::Settings(_)
            | Self::Get(_)
            | Self::Usage(_)
            | Self::Unknown(_)
            | Self::Leave
            | Self::Spectate
            | Self::Swap { .. } => true,
            Self::Spectator(args) => matches!(
                args.first().map(|a| a.to_lowercase()).as_deref(),
                None | Some("list")
            ),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListOp {
    Add,
    Del,
    Clear,
}

/// The names `/pp help` lists, for "did you mean".
pub const NAMES: &[&str] = &[
    "help",
    "status",
    "chambers",
    "pulls",
    "esp",
    "name",
    "home",
    "whitelist",
    "killaura",
    "visualrange",
    "autolog",
    "friend",
    "autoeat",
    "autototem",
    "autoarmor",
    "autorespawn",
    "autoreconnect",
    "notify",
    "afk",
    "look",
    "drop",
    "limit",
    "setup",
    "reset",
    "leave",
    "settings",
    "get",
    "set",
    "unset",
    "owner",
    "webhook",
    "apiuser",
    "restart",
    "reconnect",
    "requeue",
    "say",
    "rotate",
    "kick",
    "tablist",
    "inventory",
    "ignore",
    "stalk",
    "queuewarning",
    "sessionlimit",
    "tasks",
    "swap",
    "spectate",
    "detach",
    "playercam",
    "spectator",
    "actionlimiter",
    "chathistory",
    "coordobf",
];

/// Whether `word` is one of the bot's command words (what
/// `attach.commands` may list).
pub fn is_command(word: &str) -> bool {
    !word.is_empty()
        && !word.contains(char::is_whitespace)
        && !matches!(parse(word), Command::Unknown(_))
}

/// A switch word as the JSON it means.
pub(crate) fn onoff(w: &str) -> Option<String> {
    match w {
        "on" | "true" | "yes" | "enable" => Some("true".to_owned()),
        "off" | "false" | "no" | "disable" => Some("false".to_owned()),
        _ => None,
    }
}

fn number(w: &str) -> Option<String> {
    w.parse::<f64>().ok().map(|_| w.to_owned())
}

/// `<command> [on|off]`: shows `show` without an argument.
fn switch(path: &'static str, show: Command, l: &[&str], usage: &'static str) -> Command {
    match l {
        [] => show,
        [w] => onoff(w).map_or(Command::Usage(usage), |v| Command::Change(path, v)),
        _ => Command::Usage(usage),
    }
}

/// `<command> <n>`; `off` is 0.
fn count(path: &'static str, l: &[&str], usage: &'static str) -> Command {
    match l {
        [] => Command::Get(path.to_owned()),
        ["off" | "none"] => Command::Change(path, "0".to_owned()),
        [n] => number(n).map_or(Command::Usage(usage), |n| Command::Change(path, n)),
        _ => Command::Usage(usage),
    }
}

/// `add|del <id>` or `clear` on a list setting, for `l` after its name.
fn list_edit(path: &'static str, l: &[&str], usage: &'static str) -> Command {
    match l {
        [] => Command::Get(path.to_owned()),
        ["clear"] => Command::ListEdit(path, ListOp::Clear, String::new()),
        [verb @ ("add" | "del" | "rm" | "remove"), id] => Command::ListEdit(
            path,
            if *verb == "add" {
                ListOp::Add
            } else {
                ListOp::Del
            },
            (*id).to_owned(),
        ),
        _ => Command::Usage(usage),
    }
}

fn killaura(l: &[&str]) -> Command {
    const USAGE: &str = "killaura [on|off|range <n>|mobs <ids>|...] (help killaura)";
    let sw = |path: &'static str, w: &str| {
        onoff(w).map_or(Command::Usage(USAGE), |v| Command::Change(path, v))
    };
    let word = |path: &'static str, w: &str, ok: &[&str]| {
        if ok.contains(&w) {
            Command::Change(path, w.to_owned())
        } else {
            Command::Usage(USAGE)
        }
    };
    match l {
        [] => Command::Killaura,
        ["custom" | "targetcustom"] => Command::Get("auto_kill.mobs".to_owned()),
        [w] => match (onoff(w), number(w)) {
            (Some(v), _) => Command::Change("auto_kill.enabled", v),
            (_, Some(n)) => Command::Change("auto_kill.range", n),
            _ => Command::Usage(USAGE),
        },
        ["range", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("auto_kill.range", n)
        }),
        ["mobs" | "mob", list @ ..] if !list.is_empty() => {
            Command::Change("auto_kill.mobs", list.join(","))
        }
        ["tps", w] => sw("auto_kill.tps_adapt", w),
        ["delay" | "attackdelay", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("auto_kill.attack_delay_ticks", n)
        }),
        ["players" | "player", w] => sw("auto_kill.target_players", w),
        ["hostile", w] => sw("auto_kill.target_hostile", w),
        ["neutral", w] => sw("auto_kill.target_neutral", w),
        ["aggressive" | "onlyaggressive", w] => sw("auto_kill.only_aggressive", w),
        ["custom" | "targetcustom", rest @ ..] => list_edit("auto_kill.mobs", rest, USAGE),
        ["named" | "ignorenamed", w] => sw("auto_kill.skip_named", w),
        ["weaponswitch" | "switch", w] => sw("auto_kill.weapon_switch", w),
        ["weapontype" | "type", t] => word("auto_kill.weapon_type", t, &["any", "sword", "axe"]),
        ["weaponmaterial" | "material", m] => word(
            "auto_kill.weapon_material",
            m,
            &["any", "diamond", "netherite"],
        ),
        ["raycast", w] => sw("auto_kill.raycast", w),
        ["priority", p] => word("auto_kill.priority", p, &["none", "nearest"]),
        _ => Command::Usage(USAGE),
    }
}

fn visual(l: &[&str], words: &[&str]) -> Command {
    const USAGE: &str =
        "vr [on|off|enter on|off|leave on|off|cooldown <s>|ignore [add|rm <name|uuid>]|list]";
    let on = |path, w: &str| onoff(w).map_or(Command::Usage(USAGE), |v| Command::Change(path, v));
    match l {
        [] => Command::Settings("visual_range".to_owned()),
        ["list" | "who"] => Command::VrList,
        ["ignore"] => Command::Ignore(Vec::new()),
        ["ignore", verb @ ("add" | "rm" | "remove" | "del"), _] => {
            // the name as typed (case and all), not lowercased
            Command::VrIgnore(*verb == "add", words[2].to_owned())
        }
        ["enter", w] => on("visual_range.enter", w),
        ["leave", w] => on("visual_range.leave", w),
        ["cooldown", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("visual_range.cooldown_s", n)
        }),
        [w] => on("visual_range.enabled", w),
        _ => Command::Usage(USAGE),
    }
}

/// `autolog`: the auto disconnect's switches.
fn autolog(l: &[&str]) -> Command {
    const USAGE: &str = "autolog [on|off|health|totem|unknown|thunder|attached|reconnect]";
    let on = |path: &'static str, w: &str| {
        onoff(w).map_or(Command::Usage(USAGE), |v| Command::Change(path, v))
    };
    // a switch word, or a number that sets `num`
    let both = |path: &'static str, num: &'static str, w: &str| match (onoff(w), number(w)) {
        (Some(v), _) => Command::Change(path, v),
        (_, Some(n)) => Command::Change(num, n),
        _ => Command::Usage(USAGE),
    };
    match l {
        [] => Command::Settings("auto_disconnect".to_owned()),
        [w] => on("auto_disconnect.enabled", w),
        ["health", w] => both("auto_disconnect.health", "auto_disconnect.health_below", w),
        ["totem" | "totems" | "totempop", w] => {
            both("auto_disconnect.totem_pop", "auto_disconnect.min_totems", w)
        }
        ["unknown" | "unknownplayer" | "player", w] => on("auto_disconnect.unknown_player", w),
        ["thunder", w] => on("auto_disconnect.thunder", w),
        ["attached" | "whileattached" | "while", w] => on("auto_disconnect.while_attached", w),
        ["reconnect", "never" | "off" | "no"] => {
            Command::Change("auto_disconnect.reconnect", "never".to_owned())
        }
        ["reconnect", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("auto_disconnect.reconnect", n)
        }),
        _ => Command::Usage(USAGE),
    }
}

fn eat(l: &[&str]) -> Command {
    const USAGE: &str = "autoeat [on|off|<food level>|keep <n>|...] (help autoeat)";
    let num = |path: &'static str, n: &str| match n {
        "off" | "none" => Command::Change(path, "0".to_owned()),
        n => number(n).map_or(Command::Usage(USAGE), |n| Command::Change(path, n)),
    };
    let sw = |path: &'static str, w: &str| {
        onoff(w).map_or(Command::Usage(USAGE), |v| Command::Change(path, v))
    };
    match l {
        [] => Command::Settings("supplies".to_owned()),
        ["on"] => Command::Change("supplies.eat_below", "14".to_owned()),
        ["off"] => Command::Change("supplies.eat_below", "0".to_owned()),
        ["list", rest @ ..] => list_edit("supplies.food_list", rest, USAGE),
        [n] | ["below" | "hunger", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("supplies.eat_below", n)
        }),
        ["keep", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("supplies.keep_food", n)
        }),
        ["health", n] => num("supplies.eat_health", n),
        ["warning" | "warn", w] => sw("supplies.eat_warning", w),
        ["unsafe" | "allowunsafefood", w] => sw("supplies.unsafe_food", w),
        ["mode", m @ ("all" | "whitelist" | "blacklist")] => {
            Command::Change("supplies.food_mode", (*m).to_owned())
        }
        _ => Command::Usage(USAGE),
    }
}

/// `autototem`: on or off, and its options.
fn totem(l: &[&str]) -> Command {
    const USAGE: &str = "autototem [on|off|health <n>|popalert on|off|nototems on|off]";
    let sw = |path: &'static str, w: &str| {
        onoff(w).map_or(Command::Usage(USAGE), |v| Command::Change(path, v))
    };
    match l {
        [] => Command::Get("auto_totem".to_owned()),
        ["health", "off" | "none" | "always"] => Command::Change("totem.health", "0".to_owned()),
        ["health", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("totem.health", n)
        }),
        ["popalert" | "pop", w] => sw("totem.pop_alert", w),
        ["nototemsalert" | "nototems" | "none", w] => sw("totem.no_totems_alert", w),
        [w] => sw("auto_totem", w),
        _ => Command::Usage(USAGE),
    }
}

/// `afk`: on or off, a number of seconds, or an action's switch and delay.
fn afk(l: &[&str]) -> Command {
    const USAGE: &str = "afk [on|off|<seconds>|rotate|walk|jump|sneak|swing ...] (help afk)";
    let action = |a: &str| match a {
        "rotate" => Some(("anti_afk.rotate", "anti_afk.rotate_ticks")),
        "walk" => Some(("anti_afk.walk", "anti_afk.walk_ticks")),
        "jump" => Some(("anti_afk.jump", "anti_afk.jump_ticks")),
        "sneak" => Some(("anti_afk.sneak", "anti_afk.sneak_ticks")),
        // the swing's delay is the old one, in seconds
        "swing" => Some(("anti_afk.swing", "anti_afk.every_s")),
        _ => None,
    };
    let sw = |path: &'static str, w: &str| {
        onoff(w).map_or(Command::Usage(USAGE), |v| Command::Change(path, v))
    };
    match l {
        ["walk", "safe", w] | ["safewalk", w] => sw("anti_afk.safe_walk", w),
        ["jump", "liquid" | "onlyinliquid", w] | ["onlyinliquid", w] => {
            sw("anti_afk.only_in_liquid", w)
        }
        [a, w] => match action(a) {
            Some((flag, _)) => sw(flag, w),
            None => timed("anti_afk", "anti_afk.enabled", "anti_afk.every_s", l),
        },
        [a, "delay", n] => match action(a) {
            Some((_, delay)) => number(n).map_or(Command::Usage(USAGE), |n| Command::Change(delay, n)),
            None => timed("anti_afk", "anti_afk.enabled", "anti_afk.every_s", l),
        },
        _ => timed("anti_afk", "anti_afk.enabled", "anti_afk.every_s", l),
    }
}

/// `autorespawn`: on or off, and the wait in milliseconds.
fn respawn(l: &[&str]) -> Command {
    const USAGE: &str = "autorespawn [on|off|delay <ms>]";
    match l {
        [] => Command::Settings("auto_respawn".to_owned()),
        ["delay", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("auto_respawn.delay_ms", n)
        }),
        [w] => onoff(w).map_or(Command::Usage(USAGE), |v| {
            Command::Change("auto_respawn.enabled", v)
        }),
        _ => Command::Usage(USAGE),
    }
}

/// `autoreconnect`: the first wait in seconds and the attempts (0 never
/// gives up).
fn reconnect(l: &[&str]) -> Command {
    const USAGE: &str = "autoreconnect [delay <s>|attempts <n>|attempts off]";
    match l {
        [] => Command::Settings("auto_reconnect".to_owned()),
        ["delay", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("auto_reconnect.delay_s", n)
        }),
        ["attempts" | "maxattempts", "off" | "none" | "unlimited"] => {
            Command::Change("auto_reconnect.max_attempts", "0".to_owned())
        }
        ["attempts" | "maxattempts", n] => number(n).map_or(Command::Usage(USAGE), |n| {
            Command::Change("auto_reconnect.max_attempts", n)
        }),
        _ => Command::Usage(USAGE),
    }
}

/// The webhook event a word names, as its key in `notify.events`.
fn notify_event(word: &str) -> Option<&'static str> {
    Some(match word {
        "death" | "died" => "death",
        "disconnect" | "disconnected" => "disconnected",
        "autodisconnect" | "autolog" | "auto_disconnect" => "auto_disconnect",
        "totempop" | "pop" | "totem_pop" => "totem_pop",
        "nototems" | "no_totems" => "no_totems",
        "nofood" | "no_food" | "food" => "no_food",
        "enter" | "entered" | "player_entered" | "playerentered" => "player_entered",
        "online" | "connected" | "join" => "connected",
        _ => return None,
    })
}

/// `notify`: which events ping a webhook's `mention`.
fn notify(l: &[&str]) -> Command {
    const USAGE: &str = "notify [clear|<event> on|off]: death, disconnect, autolog, pop, ...";
    match l {
        [] | ["list"] => Command::Get("notify.events".to_owned()),
        ["clear" | "none"] => Command::ListEdit("notify.events", ListOp::Clear, String::new()),
        [event, w] => match (notify_event(event), onoff(w)) {
            (Some(kind), Some(v)) => Command::ListEdit(
                "notify.events",
                if v == "true" {
                    ListOp::Add
                } else {
                    ListOp::Del
                },
                kind.to_owned(),
            ),
            _ => Command::Usage(USAGE),
        },
        _ => Command::Usage(USAGE),
    }
}

/// `rotate <yaw> <pitch>`, `rotate yaw <y>` or `rotate pitch <p>`.
fn rotate(l: &[&str]) -> Command {
    const USAGE: &str = "rotate <yaw> <pitch> | yaw <y> | pitch <p>";
    let angle = |w: &str| w.parse::<f32>().ok().filter(|a| a.is_finite());
    match l {
        ["yaw", y] => angle(y).map_or(Command::Usage(USAGE), |y| Command::Rotate(Rotation::Yaw(y))),
        ["pitch", p] => angle(p).map_or(Command::Usage(USAGE), |p| {
            Command::Rotate(Rotation::Pitch(p))
        }),
        [y, p] => match (angle(y), angle(p)) {
            (Some(y), Some(p)) => Command::Rotate(Rotation::Both(y, p)),
            _ => Command::Usage(USAGE),
        },
        _ => Command::Usage(USAGE),
    }
}

/// `inv [hold <slot>|drop <slot>|swap <a> <b>]`.
fn inventory(l: &[&str]) -> Command {
    const USAGE: &str = "inv [hold <slot>|drop <slot>|swap <a> <b>] (help inv)";
    let slot = |w: &str| {
        w.parse::<usize>()
            .ok()
            .filter(|n| (1..=crate::ops::SLOTS).contains(n))
    };
    match l {
        [] | ["show" | "list"] => Command::Inventory(Inv::Show),
        ["hold" | "select", n] => slot(n)
            .filter(|n| *n <= 9)
            .map_or(Command::Usage(USAGE), |n| Command::Inventory(Inv::Hold(n))),
        ["drop", n] => slot(n).map_or(Command::Usage(USAGE), |n| Command::Inventory(Inv::Drop(n))),
        ["swap", a, b] => match (slot(a), slot(b)) {
            (Some(a), Some(b)) if a != b => Command::Inventory(Inv::Swap(a, b)),
            _ => Command::Usage(USAGE),
        },
        _ => Command::Usage(USAGE),
    }
}

/// The options of one command, for `/pp help <command>`.
pub fn help_for(word: &str) -> Option<&'static [&'static str]> {
    Some(match word {
        "killaura" | "ka" => &[
            "§b/pp killaura §7[on|off] [range <n>] [delay <ticks>]",
            "§7mobs <ids> | custom add|del|clear <id> | named on|off",
            "§7players|hostile|neutral|aggressive on|off | tps on|off",
            "§7weaponswitch on|off | weapontype any|sword|axe",
            "§7weaponmaterial any|diamond|netherite | raycast on|off",
            "§7priority none|nearest",
        ],
        "autoeat" | "eat" => &[
            "§b/pp autoeat §7[on|off] [<food level>] [keep <n>]",
            "§7health <n> | warning on|off | unsafe on|off",
            "§7mode all|whitelist|blacklist",
            "§7list [add|del <item>|clear]",
        ],
        "autototem" | "totem" => &[
            "§b/pp autototem §7[on|off]",
            "§7health <n> (0 = always) | popalert on|off",
            "§7nototems on|off",
        ],
        "afk" | "antiafk" => &[
            "§b/pp afk §7[on|off] [<seconds> = swing delay]",
            "§7swing|rotate|walk|jump|sneak on|off",
            "§7rotate|walk|jump|sneak delay <ticks>",
            "§7walk safe on|off | jump liquid on|off",
        ],
        "autoarmor" | "armor" => &["§b/pp autoarmor §7[on|off]"],
        "autorespawn" | "respawn" => &[
            "§b/pp autorespawn §7[on|off] [delay <ms>]",
            "§b/pp respawn §7respawns now if dead",
        ],
        "owner" | "owners" => &[
            "§b/pp owner §7[list] | add <name> | rm <name>",
            "§7owners may set locked settings, webhooks, restart",
            "§7the last owner can't be removed",
        ],
        "webhook" | "webhooks" | "hook" => &[
            "§b/pp webhook §7[list] | rm <n> | test <n> | reset",
            "§7add <url> [format discord|json] [events a,b|all]",
            "§7  [coords on|off]  (https, or http to localhost)",
            "§7<n> events <a,b|all> | coords on|off",
            "§7<n> mention <ids|off> | <n> format discord|json",
        ],
        "apiuser" => &[
            "§b/pp apiuser §7add <name|uuid> <password>",
            "§7rm <name|uuid> (applies after a restart)",
        ],
        "inv" | "inventory" => &[
            "§b/pp inv §7list items by slot",
            "§7slots 1-9 hotbar, 10-36 inventory, 37-40 armour, 41 off",
            "§7hold <1-9> | swap <a> <b> (one a hotbar slot)",
            "§7drop <slot> (owners)",
        ],
        "rotate" => &["§b/pp rotate §7<yaw> <pitch> | yaw <y> | pitch <p>"],
        "tasks" | "task" => &[
            "§b/pp tasks §7[list] | rm <n> (owners)",
            "§7add timed <delay> <command>",
            "§7add interval <every> <command> (10s to 7d)",
            "§7add event connect|disconnect|death <command>",
            "§7times: 90, 90s, 10m, 2h, 1d; at most 16 tasks",
        ],
        "swap" => &[
            "§b/pp swap §7a pilot watches and the bot resumes;",
            "§7a spectator who may drive takes control",
            "§7swap force (owners): drop the pilot, take control",
            "§7spectate and detach: the same for a pilot",
        ],
        "playercam" => &["§b/pp playercam §7[on|off]: spectators follow the bot's view"],
        "spectator" | "spec" => &[
            "§b/pp spectator §7[list] | on|off (owners)",
            "§7kick <name> | whitelist [add|rm <name>] (owners)",
            "§7the whitelist is who may only watch; pilots may too",
        ],
        "actionlimiter" | "al" => &[
            "§b/pp actionlimiter §7[on|off] (owners; owners are never limited)",
            "§7movement|inventory|breaking|interact|enderchest on|off",
            "§7useitem|booksigning|chat|servercommands|respawn on|off",
            "§7distance <blocks>|off | home here|bot|<x> <z> | miny <y>|off",
            "§7items list | add|rm <item> | clear",
        ],
        "chathistory" => &[
            "§b/pp chathistory §7[on|off] (owners)",
            "§7seconds <n> (up to 3600) | max <n> (up to 1000)",
            "§7spectators on|off",
        ],
        "coordobf" => &[
            "§b/pp coordobf §7(owners, EXPERIMENTAL) off | random",
            "§7constant <x> <z> (multiples of 16) | owners on|off",
            "§7only clients that connect afterwards; see the README",
        ],
        "stalk" => &["§b/pp stalk §7[list] | add|rm <name|uuid>: join/leave alerts"],
        "ignore" => &["§b/pp ignore §7[list] | add|rm <name|uuid>"],
        "queuewarning" | "qw" => &["§b/pp queuewarning §7[list] | add|rm <position>"],
        "sessionlimit" | "sessiontimelimit" => &[
            "§b/pp sessionlimit §7[<minutes>|off]",
            "§7warn add|rm <minutes before the end>",
        ],
        "autoreconnect" => &["§b/pp autoreconnect §7[delay <s>] [attempts <n>|off]"],
        "notify" => &[
            "§b/pp notify §7[<event> on|off] [clear]",
            "§7death disconnect autolog pop nototems nofood",
            "§7enter online: these ping a webhook's mention",
        ],
        _ => return None,
    })
}

/// `afk` and `look`: on or off, or a number (seconds, blocks).
fn timed(group: &'static str, on: &'static str, num: &'static str, l: &[&str]) -> Command {
    const USAGE: &str = "afk [on|off|<seconds>]  look [on|off|<blocks>]";
    match l {
        [] => Command::Settings(group.to_owned()),
        [w] | ["every" | "range", w] => match (onoff(w), number(w)) {
            (Some(v), _) if l.len() == 1 => Command::Change(on, v),
            (_, Some(n)) => Command::Change(num, n),
            _ => Command::Usage(USAGE),
        },
        _ => Command::Usage(USAGE),
    }
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

/// `pp status` or `status` -> `Status`.
pub fn parse(command: &str) -> Command {
    let mut words = command.split_whitespace();
    let mut first = words.next().unwrap_or("help");
    if first.eq_ignore_ascii_case(PREFIX) {
        first = words.next().unwrap_or("help");
    }
    let word = first.to_lowercase();
    let args: Vec<&str> = words.collect();
    let lower: Vec<String> = args.iter().map(|a| a.to_lowercase()).collect();
    let l: Vec<&str> = lower.iter().map(String::as_str).collect();
    match word.as_str() {
        "help" | "?" => match l.first() {
            Some(w) if help_for(w).is_some() => Command::HelpFor((*w).to_owned()),
            _ => Command::Help,
        },
        "status" | "s" => Command::Status,
        "chambers" | "c" | "list" => Command::Chambers,
        "pulls" | "queue" | "q" => Command::Pulls,
        "esp" | "overlay" => Command::Esp(match l.first().copied() {
            Some("on") => Some(true),
            Some("off") => Some(false),
            _ => None,
        }),
        "leave" | "disconnect" => Command::Leave,
        "swap" => match l.as_slice() {
            [] => Command::Swap { force: false },
            ["force"] => Command::Swap { force: true },
            _ => Command::Usage("swap [force]"),
        },
        "spectate" | "detach" if args.is_empty() => Command::Spectate,
        "spectate" | "detach" => Command::Usage("spectate"),
        "playercam" => match l.as_slice() {
            [] => Command::Playercam(None),
            [w] => onoff(w).map_or(Command::Usage("playercam [on|off]"), |v| {
                Command::Playercam(Some(v == "true"))
            }),
            _ => Command::Usage("playercam [on|off]"),
        },
        "spectator" | "spec" => Command::Spectator(owned(&args)),
        "actionlimiter" | "al" => Command::ActionLimiter(owned(&args)),
        "chathistory" => Command::ChatHistory(owned(&args)),
        "coordobf" => Command::CoordObf(owned(&args)),
        "base" | "name" => Command::Base(args.join(" ")),
        // nothing after these: "/pp reset no" must not count as a reset
        "home" if args.is_empty() => Command::Home(None),
        "home" if args.len() == 3 => {
            let coord = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite());
            match (coord(args[0]), coord(args[1]), coord(args[2])) {
                (Some(x), Some(y), Some(z)) => {
                    let pos = crate::config::HomePos::new(x, y, z);
                    if pos.is_valid() {
                        Command::Home(Some(pos))
                    } else {
                        Command::Usage("home")
                    }
                }
                _ => Command::Usage("home"),
            }
        }
        "home" => Command::Usage("home"),
        "reset" if args.is_empty() => Command::Reset,
        "reset" => Command::Usage("reset"),
        "setup" => Command::Setup(args.join(" ")),
        "whitelist" | "wl" => Command::Whitelist(owned(&args)),
        "killaura" | "ka" => killaura(&l),
        "visualrange" | "vr" => visual(&l, &args),
        "autolog" | "autodisconnect" | "ad" => autolog(&l),
        "friend" | "friends" | "f" => Command::Friend(owned(&args)),
        "autoeat" | "eat" => eat(&l),
        "autototem" | "totem" => totem(&l),
        "autoarmor" | "armor" => switch(
            "auto_armor",
            Command::Get("auto_armor".to_owned()),
            &l,
            "autoarmor [on|off]",
        ),
        "respawn" if l.is_empty() => Command::RespawnNow,
        "autorespawn" | "respawn" => respawn(&l),
        "autoreconnect" => reconnect(&l),
        "notify" => notify(&l),
        "afk" | "antiafk" => afk(&l),
        "look" => timed("auto_look", "auto_look.enabled", "auto_look.range", &l),
        "drop" => count("drop_pearls", &l, "drop <n>"),
        "limit" => count("pearl_limit", &l, "limit <n>|off"),
        "owner" | "owners" => Command::Owner(owned(&args)),
        "webhook" | "webhooks" | "hook" => Command::Webhook(owned(&args)),
        "apiuser" => Command::ApiUser(owned(&args)),
        "restart" if args.is_empty() => Command::Restart,
        "restart" => Command::Usage("restart"),
        "reconnect" if args.is_empty() => Command::Reconnect(false),
        "requeue" if args.is_empty() => Command::Reconnect(true),
        "reconnect" | "requeue" => Command::Usage("reconnect"),
        "say" if !args.is_empty() => Command::Say(args.join(" ")),
        "say" => Command::Usage("say <text>"),
        "rotate" => rotate(&l),
        "kick" if args.len() <= 1 => Command::Kick(args.first().map(|a| (*a).to_owned())),
        "kick" => Command::Usage("kick [player]"),
        "tablist" | "tab" | "players" => match l.as_slice() {
            [] => Command::Tablist(1),
            [n] => n
                .parse::<usize>()
                .ok()
                .filter(|n| *n >= 1)
                .map_or(Command::Usage("tablist [page]"), Command::Tablist),
            _ => Command::Usage("tablist [page]"),
        },
        "inventory" | "inv" => inventory(&l),
        "ignore" => Command::Ignore(owned(&args)),
        "stalk" => Command::Stalk(owned(&args)),
        "queuewarning" | "qw" => Command::QueueWarning(owned(&args)),
        "sessionlimit" | "sessiontimelimit" | "stl" => Command::SessionLimit(owned(&args)),
        "tasks" | "task" => Command::Tasks(owned(&args)),
        "settings" | "setting" | "config" => Command::Settings(args.join(" ")),
        "get" => match args.as_slice() {
            [path] => Command::Get((*path).to_owned()),
            _ => Command::Usage("get <path>"),
        },
        "set" => match args.as_slice() {
            [path, value @ ..] if !value.is_empty() => {
                Command::Set((*path).to_owned(), value.join(" "))
            }
            _ => Command::Usage("set <path> <value>"),
        },
        "unset" => match args.as_slice() {
            [path] => Command::Unset((*path).to_owned()),
            _ => Command::Usage("unset <path>"),
        },
        _ => Command::Unknown(word),
    }
}

pub const HELP: &[&str] = &[
    "§b/pp status §7- bot status",
    "§b/pp chambers §7- list chambers",
    "§b/pp pulls §7- pull queue",
    "§b/pp esp [on|off] §7- outlines",
    "§b/pp name [name|off] §7- base name for load",
    "§b/pp home [<x> <y> <z>] §7- set home here or at coords",
    "§b/pp whitelist [add|rm name] §7- who may join",
    "§b/pp killaura [on|off|range|mobs|...] §7help ka",
    "§b/pp vr [on|off|enter|leave|ignore|list]",
    "§b/pp autolog [on|off|health|totem|reconnect]",
    "§b/pp friend [list|add|rm name]",
    "§b/pp autoeat [on|off|n|...] §7eat below n food",
    "§b/pp autototem [on|off|health n|...]",
    "§b/pp autoarmor [on|off]",
    "§b/pp autorespawn [on|off|delay ms]",
    "§b/pp autoreconnect [delay s|attempts n]",
    "§b/pp notify [event on|off] §7webhook pings",
    "§b/pp afk [on|off|s|rotate|walk|...]",
    "§b/pp look [on|off|n]",
    "§b/pp drop <n> §7- pearls dropped per pull",
    "§b/pp limit <n> §7- chambers per player",
    "§b/pp settings [group] §7- every setting",
    "§b/pp get|set|unset <path> [value]",
    "§b/pp setup <name> §7- new station",
    "§b/pp reset §7- forget all chambers",
    "§b/pp leave §7- disconnect",
    "§b/pp reconnect §7- rejoin now",
    "§b/pp respawn §7- respawn if dead",
    "§b/pp rotate <yaw> <pitch>",
    "§b/pp tablist [page] §7- players online",
    "§b/pp inv [hold|drop|swap ...] §7help inv",
    "§b/pp ignore|stalk [list|add|rm name]",
    "§b/pp queuewarning [add|rm pos]",
    "§b/pp sessionlimit [min|off|warn ...]",
    "§b/pp swap [force] §7- watch, or take control",
    "§b/pp spectator [list|on|off|kick|whitelist]",
    "§b/pp playercam [on|off] §7- spectators follow",
    "§b/pp owner [list|add|rm name]",
    "§7owners: webhook apiuser tasks say kick restart",
    "§7owners: actionlimiter chathistory coordobf",
    "§b/pp help <command> §7- its options",
    "§7also /<command> or !<command> without pp",
];

/// A thing to highlight.
#[derive(Clone, Debug, Hash, PartialEq)]
pub struct Mark {
    pub pos: BlockPos,
    /// What the outline is drawn from (the block that's there).
    pub block: BlockState,
    /// The floating label (`§` colours); empty for none.
    pub label: String,
    /// The outline's colour, `0xRRGGBB`.
    pub color: i32,
    /// Outline a thin pad on the floor instead of the whole block.
    pub pad: bool,
    /// Optional exact sub-block coordinates for a floor pad.
    pub exact: Option<crate::config::HomePos>,
}

/// A stable colour per player, from their UUID.
pub fn owner_color(owner: Uuid) -> i32 {
    const COLORS: [i32; 8] = [
        0x55FFFF, 0xFF55FF, 0xFFAA00, 0x55FF55, 0x5555FF, 0xFF5555, 0xFFFF55, 0xAAAAFF,
    ];
    COLORS[(owner.as_u128() % COLORS.len() as u128) as usize]
}

/// What the overlay shows to the current pilot.
#[derive(Debug, Default)]
pub struct Overlay {
    /// The attach it was built for (the attach's start time).
    pub attach_since: Option<u64>,
    pub enabled: bool,
    /// Ids handed out since the pilot came: `FIRST_ID..FIRST_ID + high`.
    high: i32,
    /// Some of them may be on the pilot's screen.
    maybe_shown: bool,
    shown: Option<u64>,
}

impl Overlay {
    /// A new pilot: nothing shown yet, overlay on.
    pub fn new_pilot(&mut self, since: u64) {
        *self = Self {
            attach_since: Some(since),
            enabled: true,
            ..Self::default()
        };
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The pilot's client got a new world (a respawn or a dimension
    /// change): draw again; on or off stays. The removal still goes out:
    /// a redraw may have reached the new world before this was known.
    pub fn new_view(&mut self) {
        self.shown = None;
    }

    /// The packets that bring the pilot's view up to date with `marks`
    /// (nothing if it's already showing them).
    pub fn update(&mut self, marks: &[Mark]) -> Vec<ClientboundGamePacket> {
        let want = self.enabled.then(|| {
            let mut h = std::hash::DefaultHasher::new();
            marks.hash(&mut h);
            h.finish()
        });
        if want == self.shown {
            return Vec::new();
        }
        let mut out = Vec::new();
        // every id ever used: each update stands alone, so a dropped one
        // leaves nothing behind
        if self.maybe_shown {
            out.push(ClientboundGamePacket::RemoveEntities(
                ClientboundRemoveEntities {
                    entity_ids: (0..self.high)
                        .map(|i| MinecraftEntityId(FIRST_ID + i))
                        .collect(),
                },
            ));
            self.maybe_shown = false;
        }
        if want.is_some() {
            let mut next = FIRST_ID;
            for m in marks {
                out.extend(outline_packets(next, m));
                next += 1;
                if !m.label.is_empty() {
                    out.extend(label_packets(next, m));
                    next += 1;
                }
            }
            self.high = self.high.max(next - FIRST_ID);
            self.maybe_shown = next > FIRST_ID;
        }
        self.shown = want;
        out
    }
}

fn add(id: i32, kind: EntityKind, position: Vec3) -> ClientboundGamePacket {
    ClientboundGamePacket::AddEntity(ClientboundAddEntity {
        id: MinecraftEntityId(id),
        uuid: Uuid::from_u128(0x7EAD_0000_0000_0000_0000_0000_0000_0000 | u128::from(id as u32)),
        entity_type: kind,
        position,
        x_rot: 0,
        y_rot: 0,
        y_head_rot: 0,
        data: 0,
        movement: QuantizedVelocity::default(),
    })
}

fn data(id: i32, items: Vec<(u8, EntityDataValue)>) -> ClientboundGamePacket {
    ClientboundGamePacket::SetEntityData(ClientboundSetEntityData {
        id: MinecraftEntityId(id),
        packed_items: EntityMetadataItems(
            items
                .into_iter()
                .map(|(index, value)| EntityDataItem { index, value })
                .collect(),
        ),
    })
}

// 1.21.4 metadata indexes
const FLAGS: u8 = 0; // entity flags; 0x40 glowing
const TRANSLATION: u8 = 11;
const SCALE: u8 = 12;
const BILLBOARD: u8 = 15;
const BRIGHTNESS: u8 = 16;
const VIEW_RANGE: u8 = 17;
const GLOW_COLOR: u8 = 22;
const BLOCK_STATE: u8 = 23;
const TEXT: u8 = 23;
const BACKGROUND: u8 = 25;
const TEXT_STYLE: u8 = 27; // 0x02 see through

fn v(x: f32, y: f32, z: f32) -> EntityDataValue {
    EntityDataValue::Vector3(Vec3f32 { x, y, z })
}

/// A glowing copy of the block (the outline shows through walls).
fn outline_packets(id: i32, m: &Mark) -> [ClientboundGamePacket; 2] {
    let p = m.pos;
    let (spawn_pos, translation, scale) = if m.pad {
        if let Some(exact) = m.exact {
            (
                Vec3::new(exact.x() - 0.3, exact.y(), exact.z() - 0.3),
                v(0.0, 0.0, 0.0),
                v(0.6, 0.05, 0.6),
            )
        } else {
            (
                Vec3::new(f64::from(p.x), f64::from(p.y), f64::from(p.z)),
                v(0.2, 0.0, 0.2),
                v(0.6, 0.05, 0.6),
            )
        }
    } else {
        (
            Vec3::new(f64::from(p.x), f64::from(p.y), f64::from(p.z)),
            v(-0.01, -0.01, -0.01),
            v(1.02, 1.02, 1.02),
        )
    };
    [
        add(id, EntityKind::BlockDisplay, spawn_pos),
        data(
            id,
            vec![
                (FLAGS, EntityDataValue::Byte(0x40)),
                (TRANSLATION, translation),
                (SCALE, scale),
                (BRIGHTNESS, EntityDataValue::Int(15 << 4 | 15 << 20)),
                (VIEW_RANGE, EntityDataValue::Float(4.0)),
                (GLOW_COLOR, EntityDataValue::Int(m.color)),
                (BLOCK_STATE, EntityDataValue::BlockState(m.block)),
            ],
        ),
    ]
}

/// A label above the block, facing the viewer, readable through walls.
fn label_packets(id: i32, m: &Mark) -> [ClientboundGamePacket; 2] {
    let p = m.pos;
    let lift = if m.pad { 0.6 } else { 1.4 };
    [
        add(
            id,
            EntityKind::TextDisplay,
            Vec3::new(
                f64::from(p.x) + 0.5,
                f64::from(p.y) + lift,
                f64::from(p.z) + 0.5,
            ),
        ),
        data(
            id,
            vec![
                (BILLBOARD, EntityDataValue::Byte(3)),
                (BRIGHTNESS, EntityDataValue::Int(15 << 4 | 15 << 20)),
                (VIEW_RANGE, EntityDataValue::Float(2.0)),
                (
                    TEXT,
                    EntityDataValue::FormattedText(Box::new(FormattedText::from(m.label.as_str()))),
                ),
                (BACKGROUND, EntityDataValue::Int(0x60_00_00_00)),
                (TEXT_STYLE, EntityDataValue::Byte(0x02)),
            ],
        ),
    ]
}

/// `3m`, `2h`, `5d`: how long ago, roughly.
pub fn ago(secs: u64) -> String {
    match secs {
        s if s < 60 => "<1m".to_owned(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

/// The chamber's label line: its owner and its label if it has one.
fn chamber_text(owner: &str, label: Option<&str>) -> String {
    match label {
        Some(l) => format!("§b{owner} §7{l}"),
        None => format!("§b{owner}"),
    }
}

/// A player's name if they're in the tab list, else the start of their
/// UUID.
fn tab_or_short(bot: &Client, uuid: Uuid) -> String {
    crate::pull::name_of(bot, uuid).unwrap_or_else(|| uuid.to_string()[..8].to_owned())
}

/// A chamber's owner: the name remembered with it, else the tab list's.
fn owner_name(bot: &Client, c: &crate::registry::Chamber) -> String {
    c.owner_name
        .clone()
        .unwrap_or_else(|| tab_or_short(bot, c.owner))
}

/// Every chamber trapdoor seen this run (and its dimension), so the overlay
/// can show the ones emptied before the attach. Called from the tick.
pub fn remember_trapdoors(inner: &mut Inner) {
    let Inner {
        known_trapdoors,
        registry,
        ..
    } = inner;
    let mut known: usize = known_trapdoors.values().map(HashSet::len).sum();
    for c in &registry.chambers {
        if known >= KNOWN_TRAPDOORS_CAP {
            break;
        }
        // looked up by &str: nothing is allocated for one that is known
        match known_trapdoors.get_mut(c.dimension()) {
            Some(set) => known += usize::from(set.insert(c.trapdoor)),
            None => {
                known_trapdoors.insert(c.dimension().to_owned(), HashSet::from([c.trapdoor]));
                known += 1;
            }
        }
    }
}

/// The connected people's `/pp` commands and the pilot's overlay. Commands
/// are answered at every call, the overlay only when `redraw`.
pub fn tick(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, redraw: bool) {
    let Some(handle) = &state.attach else {
        return;
    };
    crate::guest::watch(state, inner);
    let info = handle.attached();
    let human = info.as_ref().filter(|a| a.phase == AttachPhase::Human);
    if info.is_none() {
        inner.overlay.clear();
        if let Some((Some(u), _, _)) = &inner.confirm
            && !handle.spectators().iter().any(|s| s.uuid == *u)
        {
            inner.confirm = None;
        }
    }
    if let Some(a) = human
        && inner.overlay.attach_since != Some(a.since)
    {
        inner.overlay.new_pilot(a.since);
        claim_owner(state, inner, a.uuid);
        handle.notice("§b[pp] §7/pp help");
    }
    for c in handle.take_app_commands() {
        let who = Who {
            uuid: Some(c.uuid),
            owner: crate::owner::is_owner(
                &inner.station,
                &state.cfg(),
                &inner.attach_allow,
                c.uuid,
            ),
            spectator: c.spectator,
        };
        for line in answer(bot, state, inner, &c.text, who) {
            handle.notice(line);
        }
    }
    if !redraw || human.is_none() {
        return;
    }
    let marks = marks(bot, state, inner);
    // one batch: the attach keeps or drops it whole
    handle.send_to_client(inner.overlay.update(&marks));
}

/// The first pilot who is the owner by default has it kept in station.json
/// (see [`crate::owner`]).
fn claim_owner(state: &State, inner: &mut crate::Guard<'_>, pilot: Uuid) {
    let Some(owners) =
        crate::owner::claim(&inner.station, &state.cfg(), &inner.attach_allow, pilot)
    else {
        return;
    };
    let mut next = inner.station.clone();
    next.owners = Some(owners);
    match crate::admin::commit(state, inner, next) {
        Ok(()) => {
            println!("owner stored: {pilot}");
            let cfg = state.cfg();
            crate::guest::sync(state, inner, Some(&cfg), &cfg);
        }
        Err(e) => eprintln!("can't store the owner: {e}"),
    }
}

/// How far from the bot a mark is drawn: what the client can see.
pub const VIEW_BLOCKS: f64 = 96.0;

/// Whether `pos` is in the client's view from `me` (anywhere if the bot's
/// position isn't known).
pub fn in_view(me: Option<Vec3>, pos: BlockPos) -> bool {
    me.is_none_or(|me| me.distance_squared_to(pos.center()) <= VIEW_BLOCKS * VIEW_BLOCKS)
}

/// What the overlay marks in the bot's current world.
fn marks(bot: &Client, state: &State, inner: &Inner) -> Vec<Mark> {
    // no world known (a world change under way): nothing
    let Ok(dimension) = bot.world_name().map(|w| w.to_string()) else {
        return Vec::new();
    };
    let dim = Some(dimension.as_str());
    let world = bot.world().ok();
    let world_guard = world.as_ref().map(|w| w.read());
    let block_at = |pos: BlockPos| {
        world_guard
            .as_ref()
            .and_then(|w| w.get_block_state(pos))
            .unwrap_or_default()
    };
    let me = bot.position().ok();
    let mut active_pos = std::collections::HashSet::new();
    let mut marks: Vec<Mark> = inner
        .registry
        .chambers
        .iter()
        .filter(|c| c.in_dimension(dim) && in_view(me, c.trapdoor))
        .map(|c| {
            active_pos.insert(c.trapdoor);
            Mark {
                pos: c.trapdoor,
                block: block_at(c.trapdoor),
                label: chamber_text(
                    &owner_name(bot, c),
                    c.label.as_deref().or(inner.base_name.as_deref()),
                ),
                color: owner_color(c.owner),
                pad: false,
                exact: None,
            }
        })
        .collect();
    // chambers whose pearl is gone: still a trapdoor, nobody's
    if let Some(set) = inner.known_trapdoors.get(&dimension) {
        for &pos in set {
            if !in_view(me, pos) || active_pos.contains(&pos) {
                continue;
            }
            let block = block_at(pos);
            if is_pull_trapdoor(BlockKind::from(block)) {
                marks.push(Mark {
                    pos,
                    block,
                    label: "§7empty".to_owned(),
                    color: 0xAAAAAA,
                    pad: false,
                    exact: None,
                });
            }
        }
    }
    if marks.len() > MAX_MARKS {
        if let Some(me) = me {
            let far = |m: &Mark| me.distance_squared_to(m.pos.center()) as i64;
            marks.select_nth_unstable_by_key(MAX_MARKS, far);
        }
        marks.truncate(MAX_MARKS);
    }
    marks.sort_by_key(|m| (m.pos.x, m.pos.y, m.pos.z));
    if let Some(home) = inner.home.as_ref().filter(|h| h.dimension == dimension) {
        marks.push(Mark {
            pos: home.pos.block_pos(),
            block: BlockState::from(BlockKind::LimeStainedGlass),
            label: String::new(),
            color: 0x55FF55,
            pad: true,
            exact: Some(home.pos),
        });
    }
    // the barrel is where home is
    let home_dim = inner
        .home
        .as_ref()
        .map_or(crate::registry::DEFAULT_DIMENSION, |h| h.dimension.as_str());
    if let Some(barrel) = state.cfg().supplies.barrel
        && home_dim == dimension
    {
        marks.push(Mark {
            pos: barrel,
            block: block_at(barrel),
            label: String::new(),
            color: 0xFFFF55,
            pad: false,
            exact: None,
        });
    }
    marks
}

/// A destructive command goes through only when said twice within
/// [`CONFIRM_WINDOW`].
const CONFIRM_WINDOW: std::time::Duration = std::time::Duration::from_secs(20);

fn confirmed(inner: &mut Inner, by: Option<Uuid>, what: &str) -> bool {
    let now = std::time::Instant::now();
    let again = inner.confirm.take().is_some_and(|(who, w, at)| {
        who == by && w.eq_ignore_ascii_case(what) && now.duration_since(at) < CONFIRM_WINDOW
    });
    if !again {
        inner.confirm = Some((by, what.to_owned(), now));
    }
    again
}

/// Why `player` can't be put on or taken off the whitelist, if so: not the
/// one attached, and never an owner.
fn whitelist_refusal(
    owners: &[Uuid],
    attached: Option<Uuid>,
    player: Uuid,
    add: bool,
) -> Option<&'static str> {
    if add {
        return None;
    }
    if attached == Some(player) {
        return Some("you can't take yourself off while attached");
    }
    owners
        .contains(&player)
        .then_some("an owner can't be taken off: remove them as an owner first")
}

fn whitelist(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let verb = args.first().map(|a| a.to_lowercase());
    match (verb.as_deref(), args.get(1)) {
        (None, _) => {
            let mut names: Vec<String> = inner
                .attach_allow
                .iter()
                .map(|u| crate::pull::name_of(bot, *u).unwrap_or_else(|| u.to_string()))
                .collect();
            names.sort();
            vec![
                format!("§b[pp] §fmay join the bot §7({})", names.len()),
                format!("§f{}", names.join(", ")),
            ]
        }
        (Some(v), Some(name)) if args.len() == 2 && crate::ops::edit_verb(v).is_some() => {
            let add = crate::ops::edit_verb(v).unwrap_or(false);
            let Some(player) = crate::admin::player(bot, inner, name) else {
                return crate::ops::err(format!("{name} isn't online here: use their UUID"));
            };
            let me = state
                .attach
                .as_ref()
                .and_then(|h| h.attached())
                .map(|a| a.uuid);
            let owners = crate::owner::owners(&inner.station, &state.cfg(), &inner.attach_allow);
            if let Some(why) = whitelist_refusal(&owners, me, player, add) {
                return crate::ops::err(why);
            }
            match crate::admin::attach_allow(state, inner, player, add) {
                Ok(true) if add => vec![format!("§b[pp] §f{name} may join the bot")],
                Ok(true) => vec![format!("§b[pp] §f{name} may no longer join the bot")],
                Ok(false) => vec![format!(
                    "§b[pp] §f{name} was {}",
                    if add { "already on it" } else { "not on it" }
                )],
                Err(e) => crate::ops::err(e),
            }
        }
        _ => crate::ops::err("use /pp whitelist [add <name>|rm <name>]"),
    }
}

/// `/pp friend [list|add <name>|rm <name>]`: the top-level `friends`.
fn friends(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, args: &[String]) -> Vec<String> {
    let err = |e: &str| vec![format!("§b[pp] §c{e}")];
    let mut list = state.cfg().friends.clone();
    let verb = args.first().map(|a| a.to_lowercase());
    match (verb.as_deref(), args.get(1)) {
        (None | Some("list"), None) => {
            if list.is_empty() {
                return vec!["§b[pp] §fno friends".to_owned()];
            }
            let names: Vec<String> = list
                .iter()
                .map(|e| match e.parse::<Uuid>() {
                    Ok(u) => crate::pull::name_of(bot, u).unwrap_or_else(|| e.clone()),
                    Err(_) => e.clone(),
                })
                .collect();
            vec![
                format!("§b[pp] §ffriends §7({})", names.len()),
                format!("§f{}", names.join(", ")),
            ]
        }
        (Some(v), Some(who)) if args.len() == 2 && crate::ops::edit_verb(v).is_some() => {
            let add = crate::ops::edit_verb(v).unwrap_or(false);
            let uuid = crate::admin::player(bot, inner, who);
            let online_name = uuid.and_then(|u| crate::pull::name_of(bot, u));
            let same = |e: &String| {
                e.eq_ignore_ascii_case(who)
                    || uuid.is_some_and(|u| e.parse::<Uuid>().is_ok_and(|x| x == u))
                    || e.parse::<Uuid>().is_err()
                        && online_name
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(e))
            };
            let at = list.iter().position(same);
            match (add, at) {
                (true, Some(_)) | (false, None) => {
                    return vec![format!(
                        "§b[pp] §f{who} {} the friend list",
                        if add { "is already on" } else { "isn't on" }
                    )];
                }
                (true, None) => {
                    let Some(uuid) = uuid else {
                        return err(&format!("{who} isn't online here: use their UUID"));
                    };
                    list.push(uuid.to_string());
                }
                (false, Some(_)) => list.retain(|e| !same(e)),
            }
            match crate::settings::set_value(state, inner, "friends", list.into()) {
                Ok(()) => vec![format!(
                    "§b[pp] §f{who} {} the friend list",
                    if add { "added to" } else { "removed from" }
                )],
                Err(e) => err(&e),
            }
        }
        _ => err("use /pp friend [list|add <name>|rm <name>]"),
    }
}

/// When a change applies, as text after it.
fn applies(kind: crate::settings::Kind) -> &'static str {
    use crate::settings::Kind;
    match kind {
        Kind::Login => " §eapplies at the next login",
        k if k.waits() => " §eapplies after a restart",
        _ => "",
    }
}

/// A setting changed by `/pp set` or a shortcut. A secret's value is never
/// said back.
fn change(state: &State, inner: &mut crate::Guard<'_>, path: &str, text: &str, owner: bool) -> Vec<String> {
    match crate::settings::set_as(state, inner, path, text, owner) {
        Ok((path, shown, kind)) => vec![format!("§b[pp] §f{path} §7= §f{shown}{}", applies(kind))],
        Err(e) => vec![format!("§b[pp] §c{e}")],
    }
}

/// Most lines a settings listing has.
const LIST_LINES: usize = 24;

/// The groups, a group's settings, or one setting.
fn settings_lines(state: &State, inner: &Inner, path: &str, owner: bool) -> Vec<String> {
    use crate::settings::{Kind, entries, groups, tree};
    let over = &inner.station.settings;
    let tree = tree(&state.base(), over, &state.cfg());
    if path.trim().is_empty() {
        let list: Vec<String> = groups(&tree)
            .iter()
            .map(|(g, n)| format!("{g}§7({n})§f"))
            .collect();
        return vec![
            format!("§b[pp] §fsettings: §f{}", list.join(" ")),
            "§7/pp settings <group> · get <path> · set <path> <value> · unset <path>".to_owned(),
            "§7* is changed from config.json".to_owned(),
        ];
    }
    let list = match entries(&tree, over, &state.base().boot, path) {
        Ok(l) => l,
        Err(e) => return vec![format!("§b[pp] §c{e}")],
    };
    let home = inner
        .station
        .home
        .as_ref()
        .map(|h| crate::settings::show(&serde_json::json!(h.pos)));
    let allow = inner.station.attach_allow.is_some().then(|| {
        let mut who: Vec<String> = inner.attach_allow.iter().map(Uuid::to_string).collect();
        who.sort();
        crate::settings::show(&serde_json::json!(who))
    });
    let watch = inner.station.spectator_allow.is_some().then(|| {
        let mut who: Vec<String> = inner.spectator_allow.iter().map(Uuid::to_string).collect();
        who.sort();
        crate::settings::show(&serde_json::json!(who))
    });
    let mut lines: Vec<String> = list
        .iter()
        .take(LIST_LINES)
        .map(|e| {
            // /pp home's spot is the home, not config.json's
            if e.path == "home"
                && let Some(home) = &home
            {
                return format!("§7home §f{home} §8/pp home");
            }
            // so is the whitelist
            if e.path == "attach.allow"
                && let Some(allow) = &allow
            {
                return format!("§7attach.allow §f{allow} §8/pp whitelist");
            }
            if e.path == "attach.spectator_allow"
                && let Some(watch) = &watch
            {
                return format!("§7attach.spectator_allow §f{watch} §8/pp spectator whitelist");
            }
            if e.group {
                return format!("§b{} §7({}) /pp settings {}", e.path, e.value, e.path);
            }
            // an owner sets what is locked, for the next start
            let owned = owner
                && matches!(e.kind, Kind::Locked | Kind::Secret)
                && !matches!(
                    e.path.as_str(),
                    "chambers_file"
                        | "api.users"
                        | "webhooks"
                        | "tasks"
                        | "home"
                        | "attach.allow"
                        | "attach.spectator_allow"
                );
            let tag = match e.kind {
                Kind::Locked | Kind::Secret if owned && e.pending => " §c(after restart)",
                _ if owned => " §8restart",
                Kind::Login => " §8login",
                Kind::Locked => " §8file",
                _ => "",
            };
            let star = if e.overridden { "§e*" } else { "" };
            format!("§7{} §f{}{star}{tag}", e.path, e.value)
        })
        .collect();
    if list.len() > LIST_LINES {
        lines.push(format!("§7... and {} more", list.len() - LIST_LINES));
    }
    lines
}

/// `value` as a list entry: lowercase, without the `minecraft:` namespace
/// (item and entity ids, event keys).
fn list_entry(value: &str) -> String {
    let v = value.trim().to_ascii_lowercase();
    v.strip_prefix("minecraft:").unwrap_or(&v).to_owned()
}

/// The list `op` leaves: `list` with `entry` added, taken out or nothing.
/// `None` if it changes nothing.
fn edited_list(list: &[String], op: ListOp, entry: &str) -> Option<Vec<String>> {
    let entry = list_entry(entry);
    let at = list.iter().position(|e| list_entry(e) == entry);
    match (op, at) {
        (ListOp::Add, Some(_)) | (ListOp::Del, None) => None,
        (ListOp::Add, None) => {
            let mut out = list.to_vec();
            out.push(entry);
            Some(out)
        }
        (ListOp::Del, Some(i)) => {
            let mut out = list.to_vec();
            out.remove(i);
            Some(out)
        }
        (ListOp::Clear, _) => (!list.is_empty()).then(Vec::new),
    }
}

/// Change a list setting by one entry and say what it holds now.
fn list_edit_lines(
    state: &State,
    inner: &mut crate::Guard<'_>,
    path: &str,
    op: ListOp,
    value: &str,
) -> Vec<String> {
    let cfg = state.cfg();
    let list: Vec<String> = match path {
        "auto_kill.mobs" => cfg.auto_kill.mobs.clone(),
        "supplies.food_list" => cfg.supplies.food_list.clone(),
        "notify.events" => cfg
            .notify
            .events
            .iter()
            .map(|k| k.name().to_owned())
            .collect(),
        _ => Vec::new(),
    };
    drop(cfg);
    let Some(next) = edited_list(&list, op, value) else {
        return crate::ops::say(match op {
            ListOp::Add => format!("{path}: {value} is already there"),
            ListOp::Del => format!("{path}: {value} isn't there"),
            ListOp::Clear => format!("{path}: already empty"),
        });
    };
    match crate::settings::set_value(state, inner, path, next.clone().into()) {
        Ok(()) => vec![format!(
            "§b[pp] §f{path}: §7{}",
            if next.is_empty() {
                "empty".to_owned()
            } else {
                next.join(", ")
            }
        )],
        Err(e) => vec![format!("§b[pp] §c{e}")],
    }
}

/// The answer to one `/pp` command, as chat lines.
/// The refusal, if only an owner may say `command` and `who` is no owner.
fn gate(command: &Command, who: Who) -> Option<Vec<String>> {
    if who.spectator && !who.owner && !command.spectator_ok() {
        return Some(crate::ops::spectators_read_only());
    }
    (command.owner_only() && !who.owner).then(crate::ops::owners_only)
}

/// Answer a command as `who` says it (a task's: [`crate::ops::run_task`]).
pub fn run(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, command: &str, who: Who) -> Vec<String> {
    answer(bot, state, inner, command, who)
}

fn answer(bot: &Client, state: &State, inner: &mut crate::Guard<'_>, command: &str, who: Who) -> Vec<String> {
    use Command as C;
    let now = unix_now();
    let ago = |t: u64| ago(now.saturating_sub(t));
    let command = parse(command);
    if let Some(refused) = gate(&command, who) {
        return refused;
    }
    match command {
        C::Help => HELP.iter().map(|l| (*l).to_owned()).collect(),
        C::HelpFor(word) => help_for(&word)
            .unwrap_or_default()
            .iter()
            .map(|l| (*l).to_owned())
            .collect(),
        C::Status => {
            let online = inner.online_since.map_or_else(|| "offline".to_owned(), ago);
            let mut lines = vec![format!("§b[pp] §f{} §7online §f{online}", bot.username())];
            if let server_list::Phase::Queue { position, eta, .. } =
                inner.session.phase(std::time::Instant::now())
            {
                let eta = eta.map_or_else(|| "?".to_owned(), server_list::short);
                lines.push(format!("§7queue §e{position} §7ETA §f{eta}"));
            }
            let last = inner.last_pull.as_ref().map_or_else(
                || "none yet".to_owned(),
                |(player, outcome, t)| {
                    let word = if *outcome == Outcome::Pulled {
                        "§apulled§f"
                    } else {
                        "§cfailed§f"
                    };
                    format!("{player} {word} {} ago", ago(*t))
                },
            );
            lines.push(format!(
                "§7pulls §f{} done §7/ §f{} failed §7· waiting §f{} §7· last: §f{last}",
                inner.pulls.0,
                inner.pulls.1,
                inner.queue.len()
            ));
            let (pearls, food) = supplies::counts(bot, &state.cfg().supplies);
            lines.push(format!(
                "§7chambers §f{} §7· pearls §f{pearls} §7· food §f{food} §7· health §f{}",
                inner.registry.chambers.len(),
                bot.health()
                    .map_or_else(|_| "?".to_owned(), |h| format!("{h:.0}"))
            ));
            if let Some(tps) = state.server.lock().tps() {
                lines.push(format!("§7server §f{tps:.1} TPS"));
            }
            lines
        }
        C::Chambers => {
            let mut chambers: Vec<_> = inner
                .registry
                .chambers
                .iter()
                .map(|c| (owner_name(bot, c), c))
                .collect();
            if chambers.is_empty() {
                return vec!["§b[pp] §fno chambers yet".to_owned()];
            }
            chambers.sort_by_key(|(name, c)| (name.clone(), c.seen_at));
            let mut lines = vec![format!("§b[pp] §f{} chambers:", chambers.len())];
            for (name, c) in chambers.iter().take(20) {
                lines.push(format!(
                    "§b{name} §f{} §7at §f{} §7({}) · {} ago",
                    c.label
                        .as_deref()
                        .or(inner.base_name.as_deref())
                        .unwrap_or("-"),
                    c.trapdoor,
                    c.dimension_tag(),
                    ago(c.seen_at)
                ));
            }
            if chambers.len() > 20 {
                lines.push(format!("§7... and {} more", chambers.len() - 20));
            }
            lines
        }
        C::Pulls => {
            if inner.queue.is_empty() {
                return vec!["§b[pp] §fqueue empty".to_owned()];
            }
            let mut lines = vec!["§b[pp] §fqueue (runs when you leave):".to_owned()];
            for (i, job) in inner.queue.jobs().enumerate().take(20) {
                lines.push(format!(
                    "§f{}. §b{} §7at §f{}",
                    i + 1,
                    job.player,
                    job.trapdoor
                ));
            }
            if inner.queue.len() > 20 {
                lines.push(format!("§7... and {} more", inner.queue.len() - 20));
            }
            lines
        }
        C::Esp(on) => {
            inner.overlay.enabled = on.unwrap_or(!inner.overlay.enabled);
            vec![format!(
                "§b[pp] §foverlay {}",
                if inner.overlay.enabled {
                    "§aon"
                } else {
                    "§coff"
                }
            )]
        }
        C::Base(text) if text.is_empty() => vec![match &inner.base_name {
            Some(b) => format!("§b[pp] §fbase name §b{b}§f: §bload {b} §fpulls"),
            None => "§b[pp] §fno base name: §b/pp name <name>".to_owned(),
        }],
        C::Base(text) => match crate::set_base_name(state, inner, &text) {
            Ok(Some(b)) => vec![format!("§b[pp] §fbase name set: §bload {b} §fpulls")],
            Ok(None) => vec!["§b[pp] §fbase name off".to_owned()],
            Err(e) => vec![format!("§b[pp] §c{}", e.text())],
        },
        C::Home(pos) => {
            let res = match pos {
                None => crate::admin::set_home_here(bot, state, inner),
                Some(p) => crate::admin::set_home_at(bot, state, inner, p),
            };
            match res {
                Ok(pos) => vec![format!("§b[pp] §fhome set to §b{pos}")],
                Err(e) => vec![format!("§b[pp] §c{e}")],
            }
        }
        C::Reset => {
            if !confirmed(inner, who.uuid, "reset") {
                return vec![format!(
                    "§b[pp] §eforgets all {} chambers§f: say §b/pp reset §fagain to do it",
                    inner.registry.chambers.len()
                )];
            }
            match crate::admin::reset_chambers(state, inner) {
                Ok(backup) => vec![
                    "§b[pp] §fchambers forgotten: pearls must be thrown again".to_owned(),
                    format!(
                        "§7backup: {}",
                        backup.as_deref().unwrap_or("none (there were none)")
                    ),
                ],
                Err(e) => vec![format!("§b[pp] §c{e}")],
            }
        }
        C::Setup(name) => {
            if crate::station::parse_name(&name).ok().flatten().is_none() {
                return vec![
                    "§b[pp] §cuse §b/pp setup <name>§c: 1 to 32 letters, digits, _ or -".to_owned(),
                ];
            }
            if !confirmed(inner, who.uuid, &format!("setup {name}")) {
                return vec![format!(
                    "§b[pp] §enew station §b{name}§e: home here, all {} chambers forgotten§f. Say \
                     §b/pp setup {name} §fagain to do it",
                    inner.registry.chambers.len()
                )];
            }
            match crate::admin::setup(bot, state, inner, &name) {
                Ok((pos, backup)) => vec![
                    format!(
                        "§b[pp] §fstation §b{name}§f set up: home §b{pos}§f, chambers reset, \
                         §bload {name} §fpulls"
                    ),
                    format!(
                        "§7backup: {}",
                        backup.as_deref().unwrap_or("none (there were none)")
                    ),
                ],
                Err(e) => vec![format!("§b[pp] §c{e}")],
            }
        }
        C::Whitelist(args) => whitelist(bot, state, inner, &args),
        C::Friend(args) => friends(bot, state, inner, &args),
        C::Killaura => {
            let k = &inner.auto_kill;
            let mobs = if k.mobs.is_empty() {
                "hostile".to_owned()
            } else {
                k.mobs.join(",")
            };
            let tps = state
                .server
                .lock()
                .tps()
                .map_or_else(|| "?".to_owned(), |t| format!("{t:.1}"));
            let on = |b: bool| if b { "on" } else { "off" };
            vec![
                format!(
                    "§b[pp] §fkill aura {} §7range §f{} §7mobs §f{mobs} §7tps-adapt §f{} §7(server {tps} TPS)",
                    if k.enabled { "§aon" } else { "§coff" },
                    k.range,
                    on(k.tps_adapt)
                ),
                format!(
                    "§7players §f{} §7hostile §f{} §7neutral §f{} §7(aggressive §f{}§7) delay §f{}t §7raycast §f{} §7switch §f{}",
                    on(k.target_players),
                    on(k.target_hostile),
                    on(k.target_neutral),
                    on(k.only_aggressive),
                    k.attack_delay_ticks,
                    on(k.raycast),
                    on(k.weapon_switch)
                ),
            ]
        }
        C::ListEdit(path, op, value) => list_edit_lines(state, inner, path, op, &value),
        C::VrList => {
            if !state.cfg().visual_range.enabled {
                return vec!["§b[pp] §fvisual range is off §7(§b/pp vr on§7)".to_owned()];
            }
            let names = inner.visual.names();
            if names.is_empty() {
                return vec!["§b[pp] §fnobody in visual range".to_owned()];
            }
            vec![format!(
                "§b[pp] §f{} in visual range: §b{}",
                names.len(),
                names.join("§f, §b")
            )]
        }
        // `vr ignore` is `ignore`
        C::VrIgnore(add, name) => crate::ops::edit_names(state, inner, "ignore", add, &name),
        C::Ignore(args) => crate::ops::names(state, inner, "ignore", &args),
        C::Stalk(args) => crate::ops::names(state, inner, "stalk", &args),
        C::QueueWarning(args) => crate::ops::queue_warning(state, inner, &args),
        C::SessionLimit(args) => crate::ops::session_limit(state, inner, &args),
        C::Owner(args) => crate::ops::owner(bot, state, inner, who, &args),
        C::Webhook(args) => crate::ops::webhook(&bot.username(), state, inner, &args),
        C::ApiUser(args) => crate::ops::apiuser(bot, state, inner, &args),
        C::Tasks(args) => crate::ops::tasks(state, inner, who, &args),
        C::Restart => {
            if !confirmed(inner, who.uuid, "restart") {
                return vec![
                    "§b[pp] §ethe bot stops and the service manager starts it again§f: say \
                     §b/pp restart §fagain to do it"
                        .to_owned(),
                ];
            }
            crate::ops::restart(bot, state)
        }
        C::Reconnect(requeue) => crate::ops::reconnect(bot, state, inner, who, requeue),
        C::Say(text) => crate::ops::chat(bot, state, inner, &text),
        C::Rotate(r) => crate::ops::rotate(bot, r),
        C::RespawnNow => crate::ops::respawn(bot, state, inner, who),
        C::Kick(player) => crate::ops::kick(state, player.as_deref()),
        C::Swap { force } => crate::guest::swap(state, inner, who, force),
        C::Spectate => crate::guest::spectate(state, inner, who),
        C::Playercam(on) => crate::guest::playercam(state, inner, on),
        C::Spectator(args) => crate::guest::spectator(bot, state, inner, who, &args),
        C::ActionLimiter(args) => crate::guest::limiter(bot, state, inner, &args),
        C::ChatHistory(args) => crate::guest::history(state, inner, &args),
        C::CoordObf(args) => crate::guest::coord_obf(state, inner, &args),
        C::Tablist(page) => crate::ops::tablist(bot, page),
        C::Inventory(op) => crate::ops::inventory(bot, state, inner, who, op),
        C::Settings(group) => settings_lines(state, inner, &group, who.owner),
        C::Get(path) => settings_lines(state, inner, &path, who.owner),
        C::Set(path, text) => change(state, inner, &path, &text, who.owner),
        C::Change(path, text) => change(state, inner, path, &text, who.owner),
        C::Unset(path) => match crate::settings::unset_as(state, inner, &path, who.owner) {
            Ok((path, Some(kind))) => {
                let now = crate::settings::entries(
                    &crate::settings::tree(&state.base(), &inner.station.settings, &state.cfg()),
                    &inner.station.settings,
                    &state.base().boot,
                    &path,
                );
                let value = now
                    .ok()
                    .filter(|e| e.len() == 1)
                    .and_then(|e| e.into_iter().next())
                    .map(|e| e.value);
                vec![format!(
                    "§b[pp] §f{path} §7back to config.json{}{}",
                    value.map_or_else(String::new, |v| format!(": §f{v}")),
                    applies(kind)
                )]
            }
            Ok((path, None)) => vec![format!(
                "§b[pp] §f{path} §7isn't changed: it is config.json's"
            )],
            Err(e) => vec![format!("§b[pp] §c{e}")],
        },
        C::Usage(usage) => vec![format!("§b[pp] §cuse §b/pp {usage}")],
        C::Leave => {
            if let Some(handle) = &state.attach {
                match who.uuid {
                    Some(u) if who.spectator => handle.detach_spectator(u),
                    _ => handle.detach(),
                };
            }
            Vec::new()
        }
        C::Unknown(word) => {
            let hint = crate::settings::closest(&word, NAMES.iter().copied(), 2)
                .map_or_else(String::new, |n| format!(", did you mean §b{n}§f?"));
            vec![format!(
                "§b[pp] §cunknown command {word}§f{hint} §7(§b/pp help§7)"
            )]
        }
    }
}

#[cfg(test)]
mod confirm_tests {
    use super::*;

    #[test]
    fn a_reset_needs_saying_twice() {
        let mut inner = Inner::default();
        let (a, b) = (Some(Uuid::from_u128(1)), Some(Uuid::from_u128(2)));
        assert!(!confirmed(&mut inner, a, "reset"));
        assert!(!confirmed(&mut inner, b, "reset"), "different sender");
        assert!(confirmed(&mut inner, b, "reset"));
        assert!(!confirmed(&mut inner, b, "reset"), "used up");
        assert!(!confirmed(&mut inner, None, "setup a"));
        assert!(
            !confirmed(&mut inner, None, "setup b"),
            "another command starts over"
        );
    }
}

#[cfg(test)]
mod tests {
    use azalea::protocol::packets::ProtocolPacket;

    use super::*;

    #[test]
    fn numbers_are_numbers_not_switches() {
        let change = |p, v: &str| Command::Change(p, v.to_owned());
        for (said, want) in [
            ("pp killaura 1", change("auto_kill.range", "1")),
            ("pp killaura 0", change("auto_kill.range", "0")),
            ("pp afk 1", change("anti_afk.every_s", "1")),
            ("pp look 0", change("auto_look.range", "0")),
            ("pp look 1", change("auto_look.range", "1")),
            ("pp killaura on", change("auto_kill.enabled", "true")),
            ("pp killaura false", change("auto_kill.enabled", "false")),
            ("pp afk off", change("anti_afk.enabled", "false")),
            ("pp look true", change("auto_look.enabled", "true")),
        ] {
            assert_eq!(parse(said), want, "{said}");
        }
    }

    #[test]
    fn home_and_reset_with_words_say_how_to_use_them() {
        assert_eq!(parse("pp home x"), Command::Usage("home"));
        assert_eq!(parse("pp reset no"), Command::Usage("reset"));
        assert_eq!(parse("home base"), Command::Usage("home"));
        assert_eq!(parse("pp home"), Command::Home(None));
        assert_eq!(
            parse("pp home 10.85 64.5 -3.2"),
            Command::Home(Some(crate::config::HomePos::new(10.85, 64.5, -3.2)))
        );
        assert_eq!(parse("pp home nan 64 0"), Command::Usage("home"));
        assert_eq!(parse("pp home inf 64 0"), Command::Usage("home"));
        assert_eq!(parse("pp home 30000001 64 0"), Command::Usage("home"));
        assert_eq!(parse("pp home 1 2"), Command::Usage("home"));
        assert_eq!(parse("pp reset"), Command::Reset);
        assert!(is_command("home") && is_command("reset"));
    }

    #[test]
    fn commands() {
        assert_eq!(parse("pp"), Command::Help);
        assert_eq!(parse("pp help"), Command::Help);
        assert_eq!(parse("pp status"), Command::Status);
        assert_eq!(parse("pp STATUS"), Command::Status);
        assert_eq!(parse("pp esp off"), Command::Esp(Some(false)));
        assert_eq!(parse("pp name hogwarts"), Command::Base("hogwarts".into()));
        assert_eq!(parse("pp home"), Command::Home(None));
        assert_eq!(parse("pp reset"), Command::Reset);
        assert_eq!(
            parse("pp setup hogwarts"),
            Command::Setup("hogwarts".into())
        );
        assert_eq!(
            parse("pp whitelist add Steve"),
            Command::Whitelist(vec!["add".into(), "Steve".into()])
        );
        assert_eq!(
            parse("pp killaura RANGE 3"),
            Command::Change("auto_kill.range", "3".into())
        );
        assert_eq!(parse("pp esp ON"), Command::Esp(Some(true)));
        assert_eq!(parse("pp esp"), Command::Esp(None));
        assert_eq!(parse("pp c"), Command::Chambers);
        assert_eq!(parse("pp pulls"), Command::Pulls);
        assert_eq!(parse("pp leave"), Command::Leave);
        assert_eq!(parse("pp fly"), Command::Unknown("fly".into()));
        assert_eq!(parse("pp detach"), Command::Spectate);
        assert_eq!(parse("pp control"), Command::Unknown("control".into()));
        assert!(HELP.iter().all(|l| l.len() < 60), "one short line each");
    }

    #[test]
    fn visual_range_shortcuts() {
        let change = |p: &'static str, v: &str| Command::Change(p, v.to_owned());
        for (said, want) in [
            ("pp vr on", change("visual_range.enabled", "true")),
            (
                "pp visualrange OFF",
                change("visual_range.enabled", "false"),
            ),
            ("pp vr enter off", change("visual_range.enter", "false")),
            ("pp vr leave on", change("visual_range.leave", "true")),
            ("pp vr cooldown 30", change("visual_range.cooldown_s", "30")),
            ("pp vr", Command::Settings("visual_range".into())),
            ("pp vr list", Command::VrList),
            ("pp vr ignore", Command::Ignore(vec![])),
            (
                "pp vr ignore add Steve",
                Command::VrIgnore(true, "Steve".into()),
            ),
            (
                "vr ignore rm Steve",
                Command::VrIgnore(false, "Steve".into()),
            ),
        ] {
            assert_eq!(parse(said), want, "{said}");
        }
        for bad in [
            "pp vr maybe",
            "pp vr enter",
            "pp vr ignore add",
            "pp vr cooldown x",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
        assert!(is_command("vr") && is_command("visualrange"));
    }

    #[test]
    fn autolog_shortcuts() {
        let change = |p: &'static str, v: &str| Command::Change(p, v.to_owned());
        for (said, want) in [
            ("pp autolog on", change("auto_disconnect.enabled", "true")),
            ("pp ad OFF", change("auto_disconnect.enabled", "false")),
            (
                "autodisconnect on",
                change("auto_disconnect.enabled", "true"),
            ),
            (
                "pp ad health off",
                change("auto_disconnect.health", "false"),
            ),
            (
                "pp ad health 8",
                change("auto_disconnect.health_below", "8"),
            ),
            (
                "pp ad totem on",
                change("auto_disconnect.totem_pop", "true"),
            ),
            ("pp ad totem 2", change("auto_disconnect.min_totems", "2")),
            (
                "pp ad unknown off",
                change("auto_disconnect.unknown_player", "false"),
            ),
            (
                "pp ad thunder on",
                change("auto_disconnect.thunder", "true"),
            ),
            (
                "pp ad attached on",
                change("auto_disconnect.while_attached", "true"),
            ),
            (
                "pp ad reconnect 600",
                change("auto_disconnect.reconnect", "600"),
            ),
            (
                "pp ad reconnect never",
                change("auto_disconnect.reconnect", "never"),
            ),
            ("pp ad", Command::Settings("auto_disconnect".into())),
        ] {
            assert_eq!(parse(said), want, "{said}");
        }
        for bad in [
            "pp ad maybe",
            "pp ad health",
            "pp ad health x",
            "pp ad reconnect soon",
            "pp ad thunder 3",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
        assert!(is_command("autolog") && is_command("ad") && is_command("friend"));
    }

    #[test]
    fn friend_commands() {
        let args = |v: &[&str]| Command::Friend(v.iter().map(|s| (*s).to_owned()).collect());
        assert_eq!(parse("pp friend"), args(&[]));
        assert_eq!(parse("pp f list"), args(&["list"]));
        assert_eq!(parse("friend add Steve"), args(&["add", "Steve"]));
        assert_eq!(parse("f rm Steve"), args(&["rm", "Steve"]), "case kept");
    }

    #[test]
    fn shortcuts_are_settings() {
        let change = |p: &'static str, v: &str| Command::Change(p, v.to_owned());
        for (said, want) in [
            ("pp killaura on", change("auto_kill.enabled", "true")),
            ("pp ka OFF", change("auto_kill.enabled", "false")),
            ("pp killaura 4.5", change("auto_kill.range", "4.5")),
            (
                "pp killaura mobs zombie, husk",
                change("auto_kill.mobs", "zombie,,husk"),
            ),
            (
                "pp killaura tps off",
                change("auto_kill.tps_adapt", "false"),
            ),
            ("pp autoeat 16", change("supplies.eat_below", "16")),
            ("pp eat off", change("supplies.eat_below", "0")),
            ("pp eat keep 8", change("supplies.keep_food", "8")),
            ("pp autototem off", change("auto_totem", "false")),
            ("pp afk on", change("anti_afk.enabled", "true")),
            ("pp afk 30", change("anti_afk.every_s", "30")),
            ("pp look off", change("auto_look.enabled", "false")),
            ("pp look range 8", change("auto_look.range", "8")),
            ("pp drop 2", change("drop_pearls", "2")),
            ("pp drop off", change("drop_pearls", "0")),
            ("pp limit 5", change("pearl_limit", "5")),
        ] {
            assert_eq!(parse(said), want, "{said}");
        }
        assert_eq!(parse("pp killaura"), Command::Killaura);
        assert_eq!(parse("pp eat"), Command::Settings("supplies".into()));
        assert_eq!(parse("pp afk"), Command::Settings("anti_afk".into()));
        assert_eq!(parse("pp drop"), Command::Get("drop_pearls".into()));
        for bad in [
            "pp killaura range",
            "pp killaura sideways",
            "pp drop many",
            "pp afk maybe",
            "pp autototem 3",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
    }

    #[test]
    fn settings_commands() {
        assert_eq!(parse("pp settings"), Command::Settings(String::new()));
        assert_eq!(parse("pp settings chat"), Command::Settings("chat".into()));
        assert_eq!(parse("pp get reach"), Command::Get("reach".into()));
        assert_eq!(
            parse("pp set chat.whisper_format /w {player} {message}"),
            Command::Set("chat.whisper_format".into(), "/w {player} {message}".into()),
            "the value keeps its case and spaces"
        );
        assert_eq!(parse("pp unset reach"), Command::Unset("reach".into()));
        assert!(matches!(parse("pp set reach"), Command::Usage(_)));
        assert!(matches!(parse("pp get"), Command::Usage(_)));
        assert!(matches!(parse("pp unset a b"), Command::Usage(_)));
    }

    #[test]
    fn commands_work_without_the_prefix() {
        for (bare, prefixed) in [
            ("status", "pp status"),
            ("STATUS", "pp status"),
            ("killaura range 3", "pp killaura range 3"),
            ("set reach 3", "pp set reach 3"),
            ("settings supplies", "pp settings supplies"),
            ("whitelist add Steve", "pp whitelist add Steve"),
            ("home", "pp home"),
        ] {
            assert_eq!(parse(bare), parse(prefixed), "{bare}");
        }
        assert_eq!(parse(""), Command::Help);
        assert_eq!(parse("pp"), Command::Help);
        assert_eq!(parse("PP"), Command::Help);
        assert_eq!(parse("fly"), Command::Unknown("fly".into()));
        // every default bare name is a command; others are not
        for name in crate::config::attach_defaults().0 {
            assert!(is_command(&name), "{name}");
        }
        assert!(is_command("setup") && is_command("Settings"));
        assert!(!is_command("fly") && !is_command("") && !is_command("two words"));
        // names a server commonly has are not in the default list
        let defaults = crate::config::attach_defaults().0;
        for name in [
            "home", "help", "tp", "msg", "afk", "set", "get", "name", "leave",
        ] {
            assert!(!defaults.iter().any(|d| d == name), "{name}");
        }
    }

    #[test]
    fn an_unknown_command_gets_the_closest_name() {
        let near = |w: &str| crate::settings::closest(w, NAMES.iter().copied(), 2);
        assert_eq!(near("stauts"), Some("status"));
        assert_eq!(near("killaur"), Some("killaura"));
        assert_eq!(near("setings"), Some("settings"));
        assert_eq!(near("whitlist"), Some("whitelist"));
        assert_eq!(near("zzzzzz"), None);
        for n in NAMES {
            assert!(is_command(n), "{n} is in help and parses");
        }
    }

    fn mark(x: i32) -> Mark {
        Mark {
            pos: BlockPos::new(x, -50, 0),
            block: BlockState::default(),
            label: "§b8th".into(),
            color: 0x55FFFF,
            pad: false,
            exact: None,
        }
    }

    #[test]
    fn outline_packets_position_sub_block_home_pad() {
        let exact = crate::config::HomePos::new(10.85, 64.5, -2.2);
        let m = Mark {
            pos: exact.block_pos(),
            block: BlockState::from(BlockKind::LimeStainedGlass),
            label: String::new(),
            color: 0x55FF55,
            pad: true,
            exact: Some(exact),
        };
        let [add_pkt, _] = outline_packets(FIRST_ID, &m);
        match add_pkt {
            ClientboundGamePacket::AddEntity(p) => {
                assert!((p.position.x - (10.85 - 0.3)).abs() < 1e-9);
                assert!((p.position.y - 64.5).abs() < 1e-9);
                assert!((p.position.z - (-2.2 - 0.3)).abs() < 1e-9);
            }
            other => panic!("expected AddEntity, got {other:?}"),
        }
    }

    #[test]
    fn only_marks_in_view_are_drawn_and_nothing_is_resent() {
        let me = Some(Vec3::new(0.0, -50.0, 0.0));
        let all: Vec<i32> = (0..300).map(|i| i * 4).collect();
        let near: Vec<Mark> = all
            .iter()
            .filter(|x| in_view(me, BlockPos::new(**x, -50, 0)))
            .map(|x| mark(*x))
            .collect();
        // 0..=92 every 4 blocks (a block's centre is half a block further)
        assert_eq!(near.len(), 24);
        assert!(in_view(None, BlockPos::new(5000, 0, 0)), "no position: all");
        let mut o = Overlay::default();
        o.new_pilot(1);
        assert_eq!(o.update(&near).len(), 24 * 4);
        assert!(o.update(&near).is_empty(), "unchanged: nothing sent");
        let mut o = Overlay::default();
        o.new_pilot(1);
        let everything: Vec<Mark> = all.iter().map(|x| mark(*x)).collect();
        assert_eq!(o.update(&everything).len(), 300 * 4);
    }

    #[test]
    fn remembering_trapdoors_keeps_each_once_per_dimension() {
        let mut inner = Inner::default();
        let chamber = |x: i32, dim: Option<&str>| crate::registry::Chamber {
            pos: BlockPos::new(x, 0, 0),
            trapdoor: BlockPos::new(x, 1, 0),
            owner: Uuid::from_u128(1),
            pearl_uuid: Uuid::from_u128(u128::from(x as u32) * 10 + u128::from(dim.is_some())),
            label: None,
            owner_name: None,
            seen_at: 0,
            dimension: dim.map(str::to_owned),
            removed_at: None,
        };
        for c in [
            chamber(1, None),
            chamber(2, None),
            chamber(1, Some("minecraft:the_nether")),
        ] {
            inner.registry.upsert(c);
        }
        remember_trapdoors(&mut inner);
        remember_trapdoors(&mut inner);
        let total: usize = inner.known_trapdoors.values().map(HashSet::len).sum();
        assert_eq!(total, 3);
        assert_eq!(inner.known_trapdoors.len(), 2);
    }

    /// A new world shows the overlay again, still on or off as it was.
    #[test]
    fn a_new_view_shows_the_overlay_again() {
        let mut o = Overlay::default();
        o.new_pilot(1);
        assert_eq!(o.update(&[mark(8)]).len(), 4);
        o.new_view();
        let again = o.update(&[mark(8)]);
        assert_eq!(again.len(), 5, "the removal goes out anyway");
        assert!(o.enabled);
        o.enabled = false;
        o.new_view();
        assert!(o.update(&[mark(8)]).is_empty(), "off stays off");
    }

    #[test]
    fn overlay_sends_only_changes() {
        let mut o = Overlay::default();
        o.new_pilot(1);
        let first = o.update(&[mark(8), mark(11)]);
        // two marks: outline + label each, add + data each
        assert_eq!(first.len(), 8);
        assert!(o.update(&[mark(8), mark(11)]).is_empty(), "unchanged");
        let changed = o.update(&[mark(8)]);
        assert!(
            matches!(&changed[0], ClientboundGamePacket::RemoveEntities(r) if r.entity_ids.len() == 4)
        );
        assert_eq!(changed.len(), 1 + 4);
        o.enabled = false;
        let off = o.update(&[mark(8)]);
        assert_eq!(off.len(), 1, "only the removal");
        assert!(o.update(&[mark(8)]).is_empty());
        // no label: the outline only
        let mut bare = mark(9);
        bare.label.clear();
        o.enabled = true;
        assert_eq!(o.update(&[bare]).len(), 2);
        // a later removal covers every id used, not just the last draw's
        let ClientboundGamePacket::RemoveEntities(r) = &o.update(&[mark(8)])[0] else {
            panic!()
        };
        assert_eq!(r.entity_ids.len(), 4);
        // every packet encodes
        for p in first {
            let mut buf = Vec::new();
            p.write(&mut buf).unwrap();
            assert!(!buf.is_empty());
        }
    }

    #[test]
    fn marks_are_glowing_displays_with_the_ids_the_overlay_owns() {
        let mut o = Overlay::default();
        o.new_pilot(1);
        let packets = o.update(&[mark(8)]);
        let [
            ClientboundGamePacket::AddEntity(outline),
            ClientboundGamePacket::SetEntityData(outline_data),
            ClientboundGamePacket::AddEntity(label),
            ClientboundGamePacket::SetEntityData(_),
        ] = &packets[..]
        else {
            panic!("{packets:?}")
        };
        assert_eq!(outline.entity_type, EntityKind::BlockDisplay);
        assert_eq!(label.entity_type, EntityKind::TextDisplay);
        assert_eq!(outline.id.0, FIRST_ID);
        assert_eq!(label.id.0, FIRST_ID + 1);
        assert_eq!(
            outline.position,
            Vec3::new(8., -50., 0.),
            "at the block's corner"
        );
        let glowing = outline_data
            .packed_items
            .0
            .iter()
            .any(|i| i.index == FLAGS && i.value == EntityDataValue::Byte(0x40));
        assert!(glowing);
    }

    #[test]
    fn texts_colors_and_ages() {
        assert_eq!(chamber_text("8th", None), "§b8th");
        assert_eq!(chamber_text("8th", Some("base")), "§b8th §7base");
        assert_eq!(
            owner_color(Uuid::from_u128(1)),
            owner_color(Uuid::from_u128(1))
        );
        assert_eq!(ago(30), "<1m");
        assert_eq!(ago(7200), "2h");
        assert_eq!(ago(3 * 86400), "3d");
    }
}

#[cfg(test)]
mod list_tests {
    use super::*;

    #[test]
    fn the_whitelist_shows_as_set_by_the_pilot() {
        let (state, mut inner) = (State::default(), Inner::default());
        let who = Uuid::from_u128(7);
        let text = |inner: &Inner| settings_lines(&state, inner, "attach.allow", false).join("\n");
        assert!(!text(&inner).contains(&who.to_string()));
        inner.station.attach_allow = Some([who].into());
        inner.attach_allow = [who].into();
        let shown = text(&inner);
        assert!(shown.contains(&who.to_string()) && shown.contains("/pp whitelist"));
        inner.attach_allow.clear();
        inner.station.attach_allow = Some(Default::default());
        assert!(!text(&inner).contains(&who.to_string()), "removed: gone");
    }

    #[test]
    fn a_list_entry_is_matched_by_uuid_in_any_format() {
        let id = Uuid::from_u128(9);
        let list = [id.simple().to_string(), "Steve".to_owned()];
        assert!(
            list.iter()
                .any(|e| crate::visual::same_entry(e, &id.to_string()))
        );
        assert!(list.iter().any(|e| crate::visual::same_entry(e, "steve")));
    }

    #[test]
    fn killaura_options() {
        let change = |p: &'static str, v: &str| Command::Change(p, v.to_owned());
        let edit = |op, v: &str| Command::ListEdit("auto_kill.mobs", op, v.to_owned());
        for (said, want) in [
            ("pp ka delay 5", change("auto_kill.attack_delay_ticks", "5")),
            (
                "pp ka players on",
                change("auto_kill.target_players", "true"),
            ),
            (
                "pp ka hostile off",
                change("auto_kill.target_hostile", "false"),
            ),
            (
                "pp ka neutral on",
                change("auto_kill.target_neutral", "true"),
            ),
            (
                "pp ka aggressive off",
                change("auto_kill.only_aggressive", "false"),
            ),
            ("pp ka named off", change("auto_kill.skip_named", "false")),
            (
                "pp ka weaponswitch off",
                change("auto_kill.weapon_switch", "false"),
            ),
            (
                "pp ka weapontype axe",
                change("auto_kill.weapon_type", "axe"),
            ),
            (
                "pp ka weaponmaterial netherite",
                change("auto_kill.weapon_material", "netherite"),
            ),
            ("pp ka raycast off", change("auto_kill.raycast", "false")),
            ("pp ka priority none", change("auto_kill.priority", "none")),
            ("pp ka custom add Zombie", edit(ListOp::Add, "zombie")),
            ("pp ka custom del husk", edit(ListOp::Del, "husk")),
            ("pp ka custom clear", edit(ListOp::Clear, "")),
            ("pp ka custom", Command::Get("auto_kill.mobs".into())),
        ] {
            assert_eq!(parse(said), want, "{said}");
        }
        for bad in [
            "pp ka weapontype bow",
            "pp ka weaponmaterial gold",
            "pp ka priority weakest",
            "pp ka players maybe",
            "pp ka custom add",
            "pp ka delay many",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
    }

    #[test]
    fn eat_totem_afk_and_the_rest() {
        let change = |p: &'static str, v: &str| Command::Change(p, v.to_owned());
        let edit = |p, op, v: &str| Command::ListEdit(p, op, v.to_owned());
        for (said, want) in [
            ("pp eat health 10", change("supplies.eat_health", "10")),
            ("pp eat health off", change("supplies.eat_health", "0")),
            ("pp eat hunger 12", change("supplies.eat_below", "12")),
            ("pp eat warning on", change("supplies.eat_warning", "true")),
            ("pp eat unsafe on", change("supplies.unsafe_food", "true")),
            (
                "pp eat mode whitelist",
                change("supplies.food_mode", "whitelist"),
            ),
            ("pp eat list", Command::Get("supplies.food_list".into())),
            (
                "pp eat list add cooked_beef",
                edit("supplies.food_list", ListOp::Add, "cooked_beef"),
            ),
            (
                "pp eat list del bread",
                edit("supplies.food_list", ListOp::Del, "bread"),
            ),
            (
                "pp eat list clear",
                edit("supplies.food_list", ListOp::Clear, ""),
            ),
            ("pp totem health 8", change("totem.health", "8")),
            ("pp totem health off", change("totem.health", "0")),
            (
                "pp autototem popalert on",
                change("totem.pop_alert", "true"),
            ),
            (
                "pp totem nototems on",
                change("totem.no_totems_alert", "true"),
            ),
            ("pp totem on", change("auto_totem", "true")),
            ("pp afk rotate on", change("anti_afk.rotate", "true")),
            ("pp antiafk walk off", change("anti_afk.walk", "false")),
            (
                "pp afk jump delay 100",
                change("anti_afk.jump_ticks", "100"),
            ),
            (
                "pp afk sneak delay 40",
                change("anti_afk.sneak_ticks", "40"),
            ),
            (
                "pp afk walk safe off",
                change("anti_afk.safe_walk", "false"),
            ),
            (
                "pp afk jump liquid on",
                change("anti_afk.only_in_liquid", "true"),
            ),
            ("pp afk swing off", change("anti_afk.swing", "false")),
            ("pp afk swing delay 90", change("anti_afk.every_s", "90")),
            ("pp afk 30", change("anti_afk.every_s", "30")),
            ("pp autoarmor on", change("auto_armor", "true")),
            ("pp armor", Command::Get("auto_armor".into())),
            (
                "pp autorespawn off",
                change("auto_respawn.enabled", "false"),
            ),
            (
                "pp respawn delay 1500",
                change("auto_respawn.delay_ms", "1500"),
            ),
            (
                "pp autoreconnect delay 30",
                change("auto_reconnect.delay_s", "30"),
            ),
            (
                "pp autoreconnect attempts 5",
                change("auto_reconnect.max_attempts", "5"),
            ),
            (
                "pp autoreconnect attempts off",
                change("auto_reconnect.max_attempts", "0"),
            ),
            (
                "pp autoreconnect",
                Command::Settings("auto_reconnect".into()),
            ),
            ("pp notify", Command::Get("notify.events".into())),
            (
                "pp notify death on",
                edit("notify.events", ListOp::Add, "death"),
            ),
            (
                "pp notify pop off",
                edit("notify.events", ListOp::Del, "totem_pop"),
            ),
            (
                "pp notify autolog on",
                edit("notify.events", ListOp::Add, "auto_disconnect"),
            ),
            ("pp notify clear", edit("notify.events", ListOp::Clear, "")),
        ] {
            assert_eq!(parse(said), want, "{said}");
        }
        for bad in [
            "pp eat mode some",
            "pp eat list add",
            "pp eat health x",
            "pp totem health",
            "pp afk rotate",
            "pp afk rotate delay",
            "pp afk dance on",
            "pp autoarmor 3",
            "pp autorespawn maybe",
            "pp autoreconnect soon",
            "pp notify tuesday on",
            "pp notify death maybe",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
        for name in [
            "autoarmor",
            "autorespawn",
            "autoreconnect",
            "notify",
            "antiafk",
            "killaura",
            "ka",
            "autoeat",
            "eat",
            "autototem",
            "totem",
            "afk",
        ] {
            assert!(is_command(name), "{name}");
        }
        for name in NAMES {
            assert!(is_command(name), "{name}");
        }
    }

    #[test]
    fn every_notify_word_is_a_webhook_event() {
        for word in [
            "death",
            "disconnect",
            "autolog",
            "pop",
            "nototems",
            "nofood",
            "enter",
            "online",
        ] {
            let Command::ListEdit(_, ListOp::Add, key) = parse(&format!("notify {word} on")) else {
                panic!("{word}");
            };
            let kind: Result<crate::webhook::Kind, _> = serde_json::from_value(key.clone().into());
            assert!(kind.is_ok(), "{word} -> {key}");
        }
    }

    #[test]
    fn help_has_short_lines_and_options_per_command() {
        assert_eq!(parse("pp help"), Command::Help);
        assert_eq!(
            parse("pp help killaura"),
            Command::HelpFor("killaura".into())
        );
        assert_eq!(parse("help ka"), Command::HelpFor("ka".into()));
        assert_eq!(parse("pp help nonsense"), Command::Help);
        assert!(HELP.iter().all(|l| l.len() < 60), "{HELP:?}");
        for name in [
            "killaura",
            "autoeat",
            "autototem",
            "afk",
            "autoarmor",
            "autorespawn",
            "autoreconnect",
            "notify",
        ] {
            let lines = help_for(name).unwrap_or_else(|| panic!("{name}"));
            assert!(lines.iter().all(|l| l.len() < 80), "{lines:?}");
        }
        assert!(help_for("status").is_none());
    }

    #[test]
    fn lists_are_edited_one_entry_at_a_time() {
        let list = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let ed = |l: &[&str], op, v| edited_list(&list(l), op, v);
        assert_eq!(ed(&["a"], ListOp::Add, "B"), Some(list(&["a", "b"])));
        assert_eq!(
            ed(&["a"], ListOp::Add, "minecraft:A"),
            None,
            "already there"
        );
        assert_eq!(
            ed(&["Minecraft:Zombie", "husk"], ListOp::Del, "zombie"),
            Some(list(&["husk"]))
        );
        assert_eq!(ed(&["a"], ListOp::Del, "z"), None);
        assert_eq!(ed(&["a", "b"], ListOp::Clear, ""), Some(vec![]));
        assert_eq!(ed(&[], ListOp::Clear, ""), None);
        assert_eq!(list_entry(" Minecraft:Cooked_Beef "), "cooked_beef");
    }

    fn words(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_one_off_commands_parse() {
        assert_eq!(parse("pp owner"), Command::Owner(words(&[])));
        assert_eq!(
            parse("owner add Steve"),
            Command::Owner(words(&["add", "Steve"]))
        );
        assert_eq!(
            parse("pp webhook add https://X.test/Hook format discord"),
            Command::Webhook(words(&["add", "https://X.test/Hook", "format", "discord"])),
            "case kept"
        );
        assert_eq!(
            parse("pp apiuser add Steve PassWord123456"),
            Command::ApiUser(words(&["add", "Steve", "PassWord123456"]))
        );
        assert_eq!(parse("pp restart"), Command::Restart);
        assert_eq!(parse("pp restart now"), Command::Usage("restart"));
        assert_eq!(parse("pp reconnect"), Command::Reconnect(false));
        assert_eq!(parse("pp requeue"), Command::Reconnect(true));
        assert_eq!(
            parse("pp say Hello There"),
            Command::Say("Hello There".into())
        );
        assert_eq!(parse("pp say"), Command::Usage("say <text>"));
        assert_eq!(
            parse("pp rotate 90 -10"),
            Command::Rotate(Rotation::Both(90.0, -10.0))
        );
        assert_eq!(
            parse("pp rotate yaw 45"),
            Command::Rotate(Rotation::Yaw(45.0))
        );
        assert_eq!(
            parse("pp rotate pitch -30.5"),
            Command::Rotate(Rotation::Pitch(-30.5))
        );
        for bad in [
            "pp rotate",
            "pp rotate 90",
            "pp rotate a b",
            "pp rotate yaw",
            "pp rotate yaw x",
            "pp rotate 1 2 3",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
        // bare respawn is the new one; the old settings stay
        assert_eq!(parse("pp respawn"), Command::RespawnNow);
        assert_eq!(
            parse("pp autorespawn"),
            Command::Settings("auto_respawn".into())
        );
        assert_eq!(
            parse("pp respawn off"),
            Command::Change("auto_respawn.enabled", "false".into())
        );
        assert_eq!(parse("pp kick"), Command::Kick(None));
        assert_eq!(parse("pp kick Steve"), Command::Kick(Some("Steve".into())));
        assert_eq!(parse("pp kick a b"), Command::Usage("kick [player]"));
        assert_eq!(parse("pp tablist"), Command::Tablist(1));
        assert_eq!(parse("pp tablist 3"), Command::Tablist(3));
        assert!(matches!(parse("pp tablist 0"), Command::Usage(_)));
        assert!(matches!(parse("pp tablist x"), Command::Usage(_)));
        assert_eq!(parse("pp inv"), Command::Inventory(Inv::Show));
        assert_eq!(parse("pp inventory"), Command::Inventory(Inv::Show));
        assert_eq!(parse("pp inv hold 3"), Command::Inventory(Inv::Hold(3)));
        assert_eq!(parse("pp inv drop 12"), Command::Inventory(Inv::Drop(12)));
        assert_eq!(
            parse("pp inv swap 2 20"),
            Command::Inventory(Inv::Swap(2, 20))
        );
        for bad in [
            "pp inv hold 10",
            "pp inv hold 0",
            "pp inv drop 42",
            "pp inv swap 1 1",
            "pp inv swap 1",
            "pp inv x",
        ] {
            assert!(matches!(parse(bad), Command::Usage(_)), "{bad}");
        }
        assert_eq!(parse("pp ignore"), Command::Ignore(words(&[])));
        assert_eq!(
            parse("pp ignore add Steve"),
            Command::Ignore(words(&["add", "Steve"]))
        );
        assert_eq!(
            parse("pp stalk rm Alex"),
            Command::Stalk(words(&["rm", "Alex"]))
        );
        assert_eq!(
            parse("pp queuewarning add 10"),
            Command::QueueWarning(words(&["add", "10"]))
        );
        assert_eq!(parse("pp qw"), Command::QueueWarning(words(&[])));
        assert_eq!(
            parse("pp sessionlimit 480"),
            Command::SessionLimit(words(&["480"]))
        );
        assert_eq!(
            parse("pp sessiontimelimit off"),
            Command::SessionLimit(words(&["off"]))
        );
        assert_eq!(
            parse("pp tasks add interval 10m Say Hi"),
            Command::Tasks(words(&["add", "interval", "10m", "Say", "Hi"]))
        );
        assert_eq!(
            parse("pp vr ignore"),
            Command::Ignore(words(&[])),
            "vr ignore is ignore"
        );
        for name in [
            "owner",
            "webhook",
            "apiuser",
            "restart",
            "reconnect",
            "requeue",
            "say",
            "rotate",
            "respawn",
            "kick",
            "tablist",
            "inv",
            "inventory",
            "ignore",
            "stalk",
            "queuewarning",
            "sessionlimit",
            "tasks",
        ] {
            assert!(is_command(name), "{name}");
        }
        for name in [
            "owner",
            "webhook",
            "apiuser",
            "inv",
            "rotate",
            "tasks",
            "stalk",
            "ignore",
            "queuewarning",
            "sessionlimit",
        ] {
            assert!(help_for(name).is_some(), "{name}");
            assert!(
                help_for(name).unwrap().iter().all(|l| l.len() < 80),
                "{name}"
            );
        }
    }

    fn who(owner: bool) -> Who {
        Who {
            uuid: Some(Uuid::from_u128(1)),
            owner,
            spectator: false,
        }
    }

    #[test]
    fn owner_commands_refuse_a_pilot_and_let_an_owner_through() {
        for said in [
            "pp webhook",
            "pp webhook add https://x.test/",
            "pp apiuser add Steve LongPassword123",
            "pp restart",
            "pp say hi",
            "pp kick",
            "pp tasks",
            "pp tasks add interval 1m afk on",
            "pp inv drop 5",
        ] {
            let c = parse(said);
            assert!(c.owner_only(), "{said}");
            let refused = gate(&c, who(false)).unwrap_or_else(|| panic!("{said}"));
            assert!(refused[0].contains("only an owner"), "{said}");
            assert!(gate(&c, who(true)).is_none(), "{said}");
        }
        // what a pilot keeps
        for said in [
            "pp status",
            "pp owner",
            "pp owner list",
            "pp set reach 3",
            "pp reconnect",
            "pp requeue",
            "pp rotate 1 2",
            "pp respawn",
            "pp tablist",
            "pp inv",
            "pp inv hold 2",
            "pp inv swap 1 10",
            "pp ignore add a",
            "pp stalk add a",
            "pp queuewarning add 5",
            "pp sessionlimit 60",
            "pp whitelist",
            "pp reset",
            "pp leave",
        ] {
            let c = parse(said);
            assert!(!c.owner_only(), "{said}");
            assert!(gate(&c, who(false)).is_none(), "{said}");
        }
    }

    fn watcher(owner: bool) -> Who {
        Who {
            uuid: Some(Uuid::from_u128(2)),
            owner,
            spectator: true,
        }
    }

    #[test]
    fn the_spectator_commands_parse() {
        let a = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(parse("pp swap"), Command::Swap { force: false });
        assert_eq!(parse("swap FORCE"), Command::Swap { force: true });
        assert!(matches!(parse("pp swap now"), Command::Usage(_)));
        assert_eq!(parse("pp spectate"), Command::Spectate);
        assert_eq!(parse("pp detach"), Command::Spectate);
        assert!(matches!(parse("pp spectate now"), Command::Usage(_)));
        assert_eq!(parse("pp playercam"), Command::Playercam(None));
        assert_eq!(parse("pp playercam off"), Command::Playercam(Some(false)));
        assert!(matches!(parse("pp playercam maybe"), Command::Usage(_)));
        assert_eq!(parse("pp spec"), Command::Spectator(a(&[])));
        assert_eq!(
            parse("pp spectator whitelist add Steve"),
            Command::Spectator(a(&["whitelist", "add", "Steve"]))
        );
        assert_eq!(
            parse("pp al movement off"),
            Command::ActionLimiter(a(&["movement", "off"]))
        );
        assert_eq!(
            parse("pp actionlimiter items add TNT"),
            Command::ActionLimiter(a(&["items", "add", "TNT"]))
        );
        assert_eq!(parse("pp chathistory on"), Command::ChatHistory(a(&["on"])));
        assert_eq!(
            parse("pp coordobf constant 160 -320"),
            Command::CoordObf(a(&["constant", "160", "-320"]))
        );
        for name in [
            "swap",
            "spectate",
            "detach",
            "playercam",
            "spectator",
            "actionlimiter",
            "chathistory",
            "coordobf",
        ] {
            assert!(is_command(name), "{name}");
            assert!(NAMES.contains(&name), "{name}");
        }
        for name in [
            "swap",
            "playercam",
            "spectator",
            "actionlimiter",
            "chathistory",
            "coordobf",
        ] {
            assert!(
                help_for(name).is_some_and(|h| h.iter().all(|l| l.len() < 80)),
                "{name}"
            );
        }
    }

    #[test]
    fn the_new_owner_commands_refuse_a_pilot() {
        for said in [
            "pp actionlimiter",
            "pp al on",
            "pp chathistory",
            "pp coordobf random",
        ] {
            let c = parse(said);
            assert!(c.owner_only(), "{said}");
            assert!(
                gate(&c, who(false)).unwrap_or_else(|| panic!("{said}"))[0]
                    .contains("only an owner")
            );
            assert!(gate(&c, who(true)).is_none(), "{said}");
        }
        // a pilot swaps, flips the camera and looks at the spectators
        for said in [
            "pp swap",
            "pp spectate",
            "pp playercam",
            "pp spectator",
            "pp spectator list",
        ] {
            assert!(gate(&parse(said), who(false)).is_none(), "{said}");
        }
    }

    #[test]
    fn a_spectator_looks_and_an_owner_spectator_does_everything() {
        for said in [
            "pp status",
            "pp chambers",
            "pp pulls",
            "pp vr list",
            "pp tablist",
            "pp inv",
            "pp help",
            "pp help swap",
            "pp settings",
            "pp settings supplies",
            "pp get reach",
            "pp swap",
            "pp swap force",
            "pp spectate",
            "pp spectator",
            "pp spectator list",
            "pp leave",
            "pp nonsense",
        ] {
            assert!(gate(&parse(said), watcher(false)).is_none(), "{said}");
        }
        for said in [
            "pp set reach 3",
            "pp esp",
            "pp say hi",
            "pp kick",
            "pp home",
            "pp reset",
            "pp inv hold 2",
            "pp rotate 1 2",
            "pp reconnect",
            "pp playercam",
            "pp spectator on",
            "pp spectator kick Steve",
            "pp whitelist add x",
            "pp friend add x",
            "pp actionlimiter",
            "pp coordobf off",
            "pp owner add x",
            "pp killaura on",
        ] {
            let refused = gate(&parse(said), watcher(false)).unwrap_or_else(|| panic!("{said}"));
            assert!(refused[0].contains("only look"), "{said}");
            assert!(gate(&parse(said), watcher(true)).is_none(), "{said}");
        }
        // an owner who watches is an owner
        for said in [
            "pp set reach 3",
            "pp actionlimiter on",
            "pp say hi",
            "pp playercam",
        ] {
            assert!(gate(&parse(said), watcher(true)).is_none(), "{said}");
        }
        // and the owner-only ones stay owners', whoever says them
        assert!(gate(&parse("pp say hi"), who(false)).is_some());
    }

    #[test]
    fn a_secret_set_by_an_owner_is_never_said_back() {
        let file = serde_json::json!({
            "account": "me@example.com",
            "api": {"enabled": true, "bind": "127.0.0.1:8095", "admin_password": "hunter2hunter2"},
            "attach": {"bind": "127.0.0.1:25570"},
        });
        let (state, mut inner, dir) = crate::settings::tests::state_in("owner_secret", file);
        let pw = "a-brand-new-password";
        for path in ["api.admin_password", "account"] {
            let said = change(&state, &mut inner, path, pw, true).join("\n");
            assert!(!said.contains(pw), "{said}");
            assert!(
                said.contains("set") && said.contains("after a restart"),
                "{said}"
            );
            let pilot = change(&state, &mut inner, path, "other-new-password", false).join("\n");
            assert!(
                pilot.contains("secret") && !pilot.contains("other-new-password"),
                "{pilot}"
            );
        }
        for path in ["api", "api.admin_password", "account", "general"] {
            for owner in [false, true] {
                let said = settings_lines(&state, &inner, path, owner).join("\n");
                assert!(
                    !said.contains(pw) && !said.contains("hunter2"),
                    "{path}: {said}"
                );
                assert!(!said.contains("me@example"), "{path}: {said}");
            }
        }
        // it is in station.json for the next start, and the running one is as it was
        let saved =
            std::fs::read_to_string(crate::station::file(&state.cfg().chambers_file)).unwrap();
        assert!(saved.contains(pw));
        assert_eq!(state.cfg().api.admin_password, "hunter2hunter2");
        assert_eq!(state.cfg().account, "me@example.com");
        // a locked setting too: said to wait, the running value stays
        let said = change(&state, &mut inner, "server", "other.example", true).join("\n");
        assert!(said.contains("after a restart"), "{said}");
        assert_eq!(state.cfg().server, "localhost");
        let unset = match crate::settings::unset_as(&state, &mut inner, "server", true) {
            Ok((_, Some(kind))) => applies(kind),
            other => panic!("{other:?}"),
        };
        assert!(unset.contains("restart"));
        // the listing tells an owner which locked settings wait
        change(&state, &mut inner, "server", "other.example", true);
        let listed = settings_lines(&state, &inner, "general", true).join("\n");
        assert!(
            listed.contains("server") && listed.contains("(after restart)"),
            "{listed}"
        );
        let pilot_list = settings_lines(&state, &inner, "general", false).join("\n");
        assert!(pilot_list.contains("file"), "{pilot_list}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_an_owner_changes_the_whitelist_and_owners_stay_on_it() {
        for said in [
            "pp whitelist add Steve",
            "pp whitelist rm Steve",
            "pp wl remove Steve",
            "pp wl del Steve",
            "pp whitelist clear",
            "pp whitelist add",
        ] {
            let c = parse(said);
            assert!(c.owner_only(), "{said}");
            assert!(gate(&c, who(false)).is_some(), "{said}");
            assert!(gate(&c, who(true)).is_none(), "{said}");
        }
        // reading it is for anyone
        assert!(!parse("pp whitelist").owner_only());
        // an owner can't be taken off by anyone, nor the one attached
        let (me, steve, other) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        assert!(whitelist_refusal(&[steve], Some(me), steve, false).is_some());
        assert!(whitelist_refusal(&[steve], Some(me), me, false).is_some());
        assert!(whitelist_refusal(&[steve], Some(me), other, false).is_none());
        assert!(whitelist_refusal(&[steve], Some(me), steve, true).is_none());
    }

    #[test]
    fn a_task_is_never_given_what_needs_an_owner_to_say_it() {
        let ok = |c: &str| parse(c).task_refusal(false).is_none();
        assert!(ok("pp afk on") && ok("say hi") && ok("set reach 3") && ok("respawn"));
        for bad in [
            "owner add x",
            "owners rm x",
            "webhook list",
            "webhooks add u",
            "hook add u",
            "apiuser add a b",
            "tasks add x",
            "restart",
            "whitelist add x",
            "set account x",
            "set tasks []",
            "unset api.admin_password",
            "set coord_obf random",
            "coordobf random",
            "chathistory on",
            "actionlimiter off",
            "spectator on",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        assert!(parse("reconnect").task_refusal(true).is_some());
        assert!(parse("requeue").task_refusal(true).is_some());
        assert!(parse("reconnect").task_refusal(false).is_none());
    }

    #[test]
    fn list_edit_clear_on_empty_reports_already_empty() {
        let (state, mut inner, dir) = crate::settings::tests::state_in("pilot_clear", serde_json::json!({}));
        let out = list_edit_lines(&state, &mut inner, "notify.events", ListOp::Clear, "");
        assert!(out.join(" ").contains("already empty"), "{out:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn settings_lines_never_tag_tasks_as_restart_or_leak_offsets() {
        let (state, mut inner, dir) = crate::settings::tests::state_in(
            "pilot_settings_tags",
            serde_json::json!({
                "coord_obf": {"mode": "constant", "offset_x": 160000, "offset_z": -320000}
            }),
        );
        let general = settings_lines(&state, &inner, "general", true).join("\n");
        assert!(
            !general
                .lines()
                .any(|l| l.contains("tasks ") && l.contains("restart")),
            "{general}"
        );
        let obf = settings_lines(&state, &inner, "coord_obf", true).join("\n");
        assert!(!obf.contains("160000") && !obf.contains("-320000"), "{obf}");
        let _ = (&mut inner, std::fs::remove_dir_all(dir));
    }

    #[test]
    fn rotate_rejects_nan_and_inf_and_trapdoors_are_capped() {
        assert!(matches!(parse("pp rotate nan 0"), Command::Usage(_)));
        assert!(matches!(parse("pp rotate inf 0"), Command::Usage(_)));
        let mut inner = Inner::default();
        for i in 0..KNOWN_TRAPDOORS_CAP + 5 {
            inner.registry.chambers.push(crate::registry::Chamber {
                pos: BlockPos::new(i as i32, 64, 0),
                trapdoor: BlockPos::new(i as i32, 65, 0),
                owner: Uuid::from_u128(1),
                pearl_uuid: Uuid::from_u128(i as u128 + 10),
                label: None,
                owner_name: None,
                seen_at: 0,
                dimension: Some("minecraft:overworld".to_owned()),
                removed_at: None,
            });
        }
        remember_trapdoors(&mut inner);
        assert_eq!(inner.known_trapdoors["minecraft:overworld"].len(), KNOWN_TRAPDOORS_CAP);
    }
}
