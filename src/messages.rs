//! Every line the bot says in chat, as config templates. `{name}`
//! placeholders are filled in; a template set to `""` sends nothing.

use serde::{Deserialize, Serialize};

use crate::{
    pull::{Outcome, Reason},
    request::{Deny, Refusal},
};

/// How long after a pearl went the owner is reminded once more.
pub const PEARL_GONE_REMINDER: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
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
    /// `pull` while the bot is too far from the chamber to walk there.
    pub away: String,
    /// Answer to `forget`. `{label}` (empty if it had none). Never coordinates.
    pub forgot: String,
    /// A chamber's pearl went without a pull (whispered when it is seen,
    /// and once more after [`PEARL_GONE_REMINDER`] if no new pearl came).
    /// `{label}`.
    pub pearl_gone: String,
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
    /// The pearl went, but the owner wasn't seen arriving at the chamber.
    pub pulled_unseen: String,
    /// Said in public chat after a pull worked, e.g. `Member of divinity has
    /// been pulled!`. `{player}`. Empty (the default): nothing. The only
    /// thing the bot says in public unless `reply_to`/`notify_to` say so.
    pub pulled_public: String,
    /// Seconds to wait before saying `pulled_public` (0, the default: at
    /// once, 0 to 3600). Dropped if the bot disconnects meanwhile.
    pub public_after_pull_delay_s: f64,
    /// Any failed pull. `{reason}` is one of `reasons`.
    pub failed: String,
    /// Whispered to the owners of a pull running or queued when the bot is
    /// stopped (SIGTERM, ctrl-c).
    pub restarting: String,
    pub reasons: Reasons,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Reasons {
    pub owner_offline: String,
    pub unreachable: String,
    pub pearl_missing: String,
    pub disconnected: String,
    pub flipped: String,
    pub no_change: String,
    pub stuck: String,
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
            on_my_way: s("on my way ({label}), {left}"),
            queued: s("queued #{place} ({label}), {left}"),
            pearls_none_left: s("last pearl"),
            pearls_one_left: s("1 pearl left"),
            pearls_left: s("{count} pearls left"),
            labelled: s("newest chamber named {label}"),
            no_chamber: s("you own no pearl here"),
            bad_label: s("a name is 1 to 32 letters, digits, - or _"),
            other_world: s("your pearls are in another world"),
            away: s("I'm away from the chambers, try again soon"),
            forgot: s("forgot chamber {label}"),
            pearl_gone: s("your pearl ({label}) is gone, throw a new one"),
            unknown_chamber: s("you have no pearl by that name"),
            not_online: s("you must be online"),
            busy: s("busy"),
            pull_cooldown: s("wait {seconds}s"),
            already_queued: s("already queued"),
            queue_full: s("queue full, try later"),
            reply_cooldown: s("cooldown {seconds}s"),
            pulled: s("pulled"),
            pulled_unseen: s("your pearl went, but I didn't see you arrive"),
            pulled_public: String::new(),
            public_after_pull_delay_s: 0.0,
            failed: s("failed: {reason}"),
            restarting: s("pull cancelled: the bot is restarting, ask again"),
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

impl Reasons {
    /// Every template, with its config key.
    fn all(&self) -> [(&'static str, &str); 12] {
        [
            ("reasons.owner_offline", &self.owner_offline),
            ("reasons.unreachable", &self.unreachable),
            ("reasons.pearl_missing", &self.pearl_missing),
            ("reasons.disconnected", &self.disconnected),
            ("reasons.flipped", &self.flipped),
            ("reasons.no_change", &self.no_change),
            ("reasons.stuck", &self.stuck),
            ("reasons.owner_left", &self.owner_left),
            ("reasons.attached", &self.attached),
            ("reasons.expired", &self.expired),
            ("reasons.standby_expired", &self.standby_expired),
            ("reasons.cancelled", &self.cancelled),
        ]
    }
}

impl Messages {
    /// Every template the bot may say, with its config key (the two unused
    /// ones too: they are checked like the rest).
    pub fn all(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let own: [(&'static str, &str); 26] = [
            ("saved", &self.saved),
            ("limit_reached", &self.limit_reached),
            ("on_my_way", &self.on_my_way),
            ("queued", &self.queued),
            ("pearls_none_left", &self.pearls_none_left),
            ("pearls_one_left", &self.pearls_one_left),
            ("pearls_left", &self.pearls_left),
            ("labelled", &self.labelled),
            ("no_chamber", &self.no_chamber),
            ("bad_label", &self.bad_label),
            ("other_world", &self.other_world),
            ("away", &self.away),
            ("forgot", &self.forgot),
            ("pearl_gone", &self.pearl_gone),
            ("unknown_chamber", &self.unknown_chamber),
            ("not_online", &self.not_online),
            ("busy", &self.busy),
            ("pull_cooldown", &self.pull_cooldown),
            ("already_queued", &self.already_queued),
            ("queue_full", &self.queue_full),
            ("reply_cooldown", &self.reply_cooldown),
            ("pulled", &self.pulled),
            ("pulled_unseen", &self.pulled_unseen),
            ("pulled_public", &self.pulled_public),
            ("failed", &self.failed),
            ("restarting", &self.restarting),
        ];
        own.into_iter().chain(self.reasons.all())
    }

    /// Format `template` filling optional `{label}` (collapsing empty parens or
    /// spaces when `label` is `None`) along with `values`.
    pub fn fill_label(
        template: &str,
        label: Option<&str>,
        values: &[(&str, &dyn std::fmt::Display)],
    ) -> String {
        if let Some(label) = label {
            let mut all = Vec::with_capacity(values.len() + 1);
            all.push(("label", &label as &dyn std::fmt::Display));
            all.extend_from_slice(values);
            return fill(template, &all);
        }
        let mut all = Vec::with_capacity(values.len() + 2);
        all.push(("label", &"" as &dyn std::fmt::Display));
        all.push(("pos", &"" as &dyn std::fmt::Display));
        all.extend_from_slice(values);
        let mut words = fill(template, &all)
            .replace(" ()", "")
            .replace("()", "")
            .replace(" ,", ",");
        while let Some(i) = words.find("  ") {
            words.remove(i);
        }
        words.trim().to_owned()
    }

    /// Answer to `pull` when starting immediately, with optional chamber `label`.
    pub fn on_my_way_msg(&self, label: Option<&str>, left: &str) -> String {
        Self::fill_label(&self.on_my_way, label, &[("left", &left)])
    }

    /// Answer to `pull` when waiting behind others in queue.
    pub fn queued_msg(&self, place: usize, label: Option<&str>, left: &str) -> String {
        Self::fill_label(&self.queued, label, &[("place", &place), ("left", &left)])
    }

    /// The answer to `forget`: `forgot` with the chamber's label, or with
    /// the gap an unnamed chamber leaves closed (`forgot chamber`, not
    /// `forgot chamber ` with a space at the end).
    pub fn forgot(&self, label: Option<&str>) -> String {
        Self::fill_label(&self.forgot, label, &[("pos", &"")])
    }

    /// `pearl_gone` with the chamber's label, or without the parens.
    pub fn pearl_gone(&self, label: Option<&str>) -> String {
        Self::fill_label(&self.pearl_gone, label, &[])
    }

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
            Refusal::Away => self.away.clone(),
            Refusal::Busy => self.busy.clone(),
            Refusal::Denied(Deny::AlreadyQueued) => self.already_queued.clone(),
            Refusal::Denied(Deny::QueueFull | Deny::TooManyArmed) => self.queue_full.clone(),
            // API only (holds): not worded in the config
            Refusal::Denied(d @ (Deny::TooSoon | Deny::HoldLimit)) => d.to_string(),
        }
    }

    #[cfg(test)]
    pub fn outcome(&self, o: Outcome) -> String {
        self.outcome_for(o, None)
    }

    /// Format a job's outcome for `/msg`, including `label` when named.
    pub fn outcome_for(&self, o: Outcome, label: Option<&str>) -> String {
        let r = &self.reasons;
        let reason = match o {
            Outcome::Pulled => {
                if self.pulled.contains("{label}") {
                    return Self::fill_label(&self.pulled, label, &[]);
                }
                return match (self.pulled.is_empty(), label) {
                    (false, Some(l)) => format!("{} ({l})", self.pulled),
                    _ => self.pulled.clone(),
                };
            }
            Outcome::Failed(reason) => match reason {
                Reason::OwnerOffline => &r.owner_offline,
                Reason::Unreachable => &r.unreachable,
                Reason::PearlMissing => &r.pearl_missing,
                Reason::Disconnected => &r.disconnected,
                Reason::Flipped => &r.flipped,
                Reason::NoChange => &r.no_change,
                Reason::Stuck => &r.stuck,
                Reason::OwnerLeft => &r.owner_left,
                Reason::Attached => &r.attached,
                Reason::Expired => &r.expired,
                Reason::StandbyExpired => &r.standby_expired,
                Reason::Cancelled => &r.cancelled,
            },
        };
        Self::fill_label(&self.failed, label, &[("reason", reason)])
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
    fn forgetting_an_unnamed_chamber_leaves_no_gap() {
        let mut m = Messages::default();
        assert_eq!(m.forgot(Some("base")), "forgot chamber base");
        assert_eq!(m.forgot(None), "forgot chamber", "no space at the end");
        assert_eq!(
            m.pearl_gone(Some("base")),
            "your pearl (base) is gone, throw a new one"
        );
        assert_eq!(m.pearl_gone(None), "your pearl is gone, throw a new one");
        m.forgot = s("forgot {label} at {pos} for good");
        assert_eq!(m.forgot(Some("x")), "forgot x at  for good");
        assert_eq!(m.forgot(None), "forgot at for good");
        m.forgot = s("{label}");
        assert_eq!(m.forgot(None), "", "says nothing");
    }

    #[test]
    fn every_template_is_listed_once() {
        let m = Messages::default();
        let keys: Vec<&str> = m.all().map(|(k, _)| k).collect();
        let mut unique = keys.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(keys.len(), unique.len());
        assert_eq!(keys.len(), 25 + 1 + 12);
        assert!(
            m.all()
                .any(|(k, t)| k == "reasons.stuck" && t == m.reasons.stuck)
        );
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

    #[test]
    fn pulling_responses_format_labels_cleanly_and_keep_global_pulled_exact() {
        let m = Messages::default();
        assert_eq!(
            m.on_my_way_msg(None, "2 pearls left"),
            "on my way, 2 pearls left"
        );
        assert_eq!(
            m.on_my_way_msg(Some("base"), "2 pearls left"),
            "on my way (base), 2 pearls left"
        );
        assert_eq!(
            m.queued_msg(2, None, "1 pearl left"),
            "queued #2, 1 pearl left"
        );
        assert_eq!(
            m.queued_msg(2, Some("base"), "1 pearl left"),
            "queued #2 (base), 1 pearl left"
        );
        assert_eq!(m.outcome_for(Outcome::Pulled, None), "pulled");
        assert_eq!(
            m.outcome_for(Outcome::Pulled, Some("base")),
            "pulled (base)"
        );
        let labelled = Messages {
            pulled: s("pulled {label}"),
            failed: s("failed {label}: {reason}"),
            ..Messages::default()
        };
        assert_eq!(labelled.outcome_for(Outcome::Pulled, Some("base")), "pulled base");
        assert_eq!(
            labelled.outcome_for(Outcome::Failed(Reason::Stuck), Some("base")),
            "failed base: server didn't answer in time"
        );
        let silent = Messages {
            pulled: s(""),
            failed: s(""),
            ..Messages::default()
        };
        assert_eq!(silent.outcome_for(Outcome::Pulled, Some("base")), "");
        assert_eq!(
            silent.outcome_for(Outcome::Failed(Reason::Stuck), Some("base")),
            ""
        );
    }

    #[test]
    fn refusal_covers_hold_and_away_variants() {
        let m = Messages::default();
        assert_eq!(m.refusal(&Refusal::Away), m.away);
        assert_eq!(m.refusal(&Refusal::Denied(Deny::TooManyArmed)), m.queue_full);
        assert_eq!(m.refusal(&Refusal::Denied(Deny::TooSoon)), Deny::TooSoon.to_string());
        assert_eq!(m.refusal(&Refusal::Denied(Deny::HoldLimit)), Deny::HoldLimit.to_string());
    }
}
