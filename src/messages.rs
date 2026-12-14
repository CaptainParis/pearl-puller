//! Every line the bot says in chat, as config templates. `{name}`
//! placeholders are filled in; a template set to `""` sends nothing.

use serde::Deserialize;

use crate::{
    pull::{Outcome, Reason},
    request::{Deny, Refusal},
};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Messages {
    /// A pearl landed in a chamber and is saved.
    pub saved: String,
    /// A pearl past `pearl_limit` wasn't saved. `{limit}`.
    pub limit_reached: String,
    /// Answer to `pull`, nobody ahead. `{left}` is one of the `pearls_*`.
    pub on_my_way: String,
    /// Answer to `pull` with others ahead. `{place}`, `{left}`.
    pub queued: String,
    pub pearls_none_left: String,
    pub pearls_one_left: String,
    /// `{count}`.
    pub pearls_left: String,
    /// Answer to `label`. `{label}`.
    pub labelled: String,
    /// `label` from someone with no chamber.
    pub no_chamber: String,
    /// `label` with a name that isn't 1 to 32 letters, digits, `-` or `_`.
    pub bad_label: String,
    /// `pull` from someone whose chambers are all in another world than the
    /// bot's.
    pub other_world: String,
    /// Answer to `forget`. `{label}` (empty if it had none). Never coordinates.
    pub forgot: String,
    /// `forget` named a chamber the player doesn't have.
    pub unknown_chamber: String,
    pub not_online: String,
    /// A person is attached to the bot.
    pub busy: String,
    /// Unused (pulls have no cooldown); kept so old configs still load.
    pub pull_cooldown: String,
    pub already_queued: String,
    pub queue_full: String,
    /// Unused (a command inside `cooldown_s` gets no answer); kept so old
    /// configs still load.
    pub reply_cooldown: String,
    pub pulled: String,
    /// Said in public chat after a pull worked, e.g. `Member of divinity has
    /// been pulled!`. `{player}`. Empty (the default): nothing. The only
    /// thing the bot says in public unless `reply_to`/`notify_to` say so.
    pub pulled_public: String,
    /// Seconds to wait before saying `pulled_public` (0, the default: at
    /// once, 0 to 3600). Dropped if the bot disconnects meanwhile.
    pub public_after_pull_delay_s: f64,
    /// Any failed pull. `{reason}` is one of `reasons`.
    pub failed: String,
    pub reasons: Reasons,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Reasons {
    pub owner_offline: String,
    pub unreachable: String,
    pub pearl_missing: String,
    pub disconnected: String,
    pub flipped: String,
    pub no_change: String,
    pub stuck: String,
    pub combat: String,
    pub owner_left: String,
    pub attached: String,
    pub expired: String,
    /// A standby ran out without being fired.
    pub standby_expired: String,
    pub cancelled: String,
}

fn s(x: &str) -> String {
    x.to_owned()
}

impl Default for Messages {
    fn default() -> Self {
        Self {
            saved: s("pearl saved"),
            limit_reached: s("you already have {limit} pearls saved, not this one"),
            on_my_way: s("on my way, {left}"),
            queued: s("queued #{place}, {left}"),
            pearls_none_left: s("last pearl"),
            pearls_one_left: s("1 pearl left"),
            pearls_left: s("{count} pearls left"),
            labelled: s("newest chamber named {label}"),
            no_chamber: s("you own no pearl here"),
            bad_label: s("a name is 1 to 32 letters, digits, - or _"),
            other_world: s("your pearls are in another world"),
            forgot: s("forgot chamber {label}"),
            unknown_chamber: s("you have no pearl by that name"),
            not_online: s("you must be online"),
            busy: s("busy"),
            pull_cooldown: s("wait {seconds}s"),
            already_queued: s("already queued"),
            queue_full: s("queue full, try later"),
            reply_cooldown: s("cooldown {seconds}s"),
            pulled: s("pulled"),
            pulled_public: String::new(),
            public_after_pull_delay_s: 0.0,
            failed: s("failed: {reason}"),
            reasons: Reasons::default(),
        }
    }
}

impl Default for Reasons {
    fn default() -> Self {
        Self {
            owner_offline: s("you went offline"),
            unreachable: s("can't reach your chamber"),
            pearl_missing: s("pearl gone"),
            disconnected: s("I lost the connection, try again"),
            flipped: s("trapdoor flipped, pearl didn't go"),
            no_change: s("trapdoor didn't respond, ask an admin"),
            stuck: s("server didn't answer in time"),
            combat: s("stopped for a fight"),
            owner_left: s("you left"),
            attached: s("bot is being controlled"),
            expired: s("you didn't rejoin in time"),
            standby_expired: s("your standby ran out"),
            cancelled: s("cancelled"),
        }
    }
}

/// `template` with each `{key}` replaced by its value.
pub fn fill(template: &str, values: &[(&str, &dyn std::fmt::Display)]) -> String {
    values.iter().fold(template.to_owned(), |t, (k, v)| {
        t.replace(&format!("{{{k}}}"), &v.to_string())
    })
}

impl Messages {
    /// The end of a `pull` answer: pearls left after this one.
    pub fn left(&self, n: usize) -> String {
        match n {
            0 => self.pearls_none_left.clone(),
            1 => self.pearls_one_left.clone(),
            n => fill(&self.pearls_left, &[("count", &n)]),
        }
    }

    pub fn refusal(&self, r: &Refusal) -> String {
        match r {
            Refusal::NotOnline => self.not_online.clone(),
            Refusal::NoChamber => self.no_chamber.clone(),
            Refusal::OtherWorld => self.other_world.clone(),
            Refusal::Busy => self.busy.clone(),
            Refusal::Denied(Deny::AlreadyQueued) => self.already_queued.clone(),
            Refusal::Denied(Deny::QueueFull | Deny::TooManyArmed) => self.queue_full.clone(),
            // API only (holds): not worded in the config
            Refusal::Denied(d @ (Deny::TooSoon | Deny::HoldLimit)) => d.to_string(),
        }
    }

    pub fn outcome(&self, o: Outcome) -> String {
        let r = &self.reasons;
        let reason = match o {
            Outcome::Pulled => return self.pulled.clone(),
            Outcome::Failed(reason) => match reason {
                Reason::OwnerOffline => &r.owner_offline,
                Reason::Unreachable => &r.unreachable,
                Reason::PearlMissing => &r.pearl_missing,
                Reason::Disconnected => &r.disconnected,
                Reason::Flipped => &r.flipped,
                Reason::NoChange => &r.no_change,
                Reason::Stuck => &r.stuck,
                Reason::Combat => &r.combat,
                Reason::OwnerLeft => &r.owner_left,
                Reason::Attached => &r.attached,
                Reason::Expired => &r.expired,
                Reason::StandbyExpired => &r.standby_expired,
                Reason::Cancelled => &r.cancelled,
            },
        };
        fill(&self.failed, &[("reason", reason)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defaults say exactly what the bot said before they were
    /// configurable (the API and webhooks keep `Outcome::message`).
    #[test]
    fn defaults_match_the_fixed_texts() {
        let m = Messages::default();
        let all = [
            Reason::OwnerOffline,
            Reason::Unreachable,
            Reason::PearlMissing,
            Reason::Disconnected,
            Reason::Flipped,
            Reason::NoChange,
            Reason::Stuck,
            Reason::Combat,
            Reason::OwnerLeft,
            Reason::Attached,
            Reason::Expired,
            Reason::StandbyExpired,
            Reason::Cancelled,
        ];
        for o in all
            .map(Outcome::Failed)
            .into_iter()
            .chain([Outcome::Pulled])
        {
            assert_eq!(m.outcome(o), o.message());
        }
        for r in [
            Refusal::NotOnline,
            Refusal::NoChamber,
            Refusal::OtherWorld,
            Refusal::Busy,
            Refusal::Denied(Deny::AlreadyQueued),
            Refusal::Denied(Deny::QueueFull),
        ] {
            assert_eq!(m.refusal(&r), r.to_string());
        }
        assert_eq!(m.left(0), "last pearl");
        assert_eq!(m.left(1), "1 pearl left");
        assert_eq!(m.left(4), "4 pearls left");
    }

    #[test]
    fn templates_fill_and_unknown_keys_stay() {
        assert_eq!(
            fill(
                "queued, #{place} {left} {x}",
                &[("place", &2), ("left", &"ok")]
            ),
            "queued, #2 ok {x}"
        );
        let m = Messages {
            failed: s("no luck ({reason})"),
            ..Messages::default()
        };
        assert_eq!(
            m.outcome(Outcome::Failed(Reason::Stuck)),
            "no luck (server didn't answer in time)"
        );
    }
}
