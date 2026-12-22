//! Chat settings: which words are commands, whether commands work in public
//! chat, how public replies look, and the anti-spam suffix servers like
//! 2b2t need before they'll show the same message twice.

use rand::RngExt;
use serde::{Deserialize, Serialize};

use azalea::client_chat::ChatPacket;

use crate::messages::Messages;

/// The most a chat message may hold (vanilla's limit).
pub const MAX_CHAT: usize = 256;
/// The longest `chat.anti_spam.format`: the tag is an extra, it must leave
/// the line to the message.
const MAX_TAG_FORMAT: usize = 32;

/// What no chat template may hold: control characters (a line break ends the
/// chat line and servers kick for them) and `§` (illegal in chat).
fn illegal_in_chat(c: char) -> bool {
    c.is_control() || c == '§'
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ChatConfig {
    /// Also take commands said in public chat (`load base`). Off by default:
    /// only chat the server signs with the sender's UUID counts there, never
    /// system or plugin messages, so a nickname can't pass for a player.
    pub public_commands: bool,
    /// Also take public commands the server sends as plain `<Name> text`
    /// lines instead of signed player chat (2b2t does), the way ZenithProxy's
    /// Pearl+ plugin does: the name is looked up in the tab list. Off by
    /// default. Weaker than signed chat: a server or plugin message, a
    /// nickname (`/nick`) or a chat bridge showing `<Name>` passes as that
    /// player, who can still only load their own pearls. Turn it on only
    /// where public chat isn't signed and names can't be changed (2b2t).
    pub public_system_chat: bool,
    /// On: a command is exactly `word [label]`. Off (default): words after
    /// `word [label]` are ignored, by whisper and in public, so players can
    /// add random text to dodge a repeated message filter (2b2t), as Pearl+
    /// does.
    pub strict: bool,
    /// A `pull` word that names none of the player's chambers: `"nearest"`
    /// (default) pulls their nearest, `"refuse"` answers with
    /// `messages.unknown_chamber` and pulls nothing, as Pearl+ does for an
    /// unassigned keyword. With `"refuse"` a pull needs a label that exists.
    pub unknown_label: UnknownLabel,
    /// What a public command must start with (e.g. `!` for `!load base`).
    /// Whispers never need it.
    pub prefix: String,
    /// Accepted for config compatibility; command replies always go by `/msg`.
    pub reply_to: Target,
    /// Accepted for config compatibility; notifications go by `/msg` (except
    /// successful public-chat pulls, which reply in global chat).
    pub notify_to: Target,
    /// How a whisper is sent, e.g. `/w {player} {message}`.
    pub whisper_format: String,
    /// How a public answer looks. `{player}` and `{message}` are filled in.
    pub public_format: String,
    pub anti_spam: AntiSpam,
    pub commands: Commands,
    pub messages: Messages,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    Same,
    #[default]
    Whisper,
    Public,
}

/// Who said what in a chat packet, and whether it was public: the library's
/// split, plus two whisper lines it doesn't know (`Bob -> me: text` and
/// `Bob whispered to you: text`). Only a system line that starts with the
/// name counts, as with the other whisper forms: public chat, which comes
/// as signed player chat or a `<Name>` line, can't produce them.
pub fn split(packet: &ChatPacket) -> (Option<String>, String, bool) {
    let public = !packet.is_whisper();
    let (name, content) = packet.split_sender_and_content();
    if name.is_none()
        && let ChatPacket::System(p) = packet
        && !p.overlay
        && let Some((n, text)) = extra_whisper(&content)
    {
        return (Some(n.to_owned()), text.to_owned(), false);
    }
    (name, content, public)
}

fn extra_whisper(line: &str) -> Option<(&str, &str)> {
    let end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(line.len());
    let (name, rest) = line.split_at(end);
    let text = rest
        .strip_prefix(" -> me: ")
        .or_else(|| rest.strip_prefix(" whispered to you: "))?;
    ((1..=16).contains(&name.len()) && !text.is_empty()).then_some((name, text))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnknownLabel {
    #[default]
    Nearest,
    Refuse,
}

impl Default for ChatConfig {
    fn default() -> Self {
        Self {
            public_commands: false,
            public_system_chat: false,
            strict: false,
            unknown_label: UnknownLabel::Nearest,
            prefix: String::new(),
            reply_to: Target::Whisper,
            notify_to: Target::Whisper,
            whisper_format: "/msg {player} {message}".to_owned(),
            public_format: "{player}, {message}".to_owned(),
            anti_spam: AntiSpam::default(),
            commands: Commands::default(),
            messages: Messages::default(),
        }
    }
}

/// A random tag after each message, like ` [k3j9x0q2]`, so the server's
/// spam filter doesn't drop repeated replies.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct AntiSpam {
    pub enabled: bool,
    /// Random characters per tag, 1 to 64.
    pub length: usize,
    /// The characters the tag is made of.
    pub chars: String,
    /// Where the tag goes: `{}` is replaced by it.
    pub format: String,
    /// Tag whispers too (public messages always are, when enabled).
    pub whispers: bool,
}

impl Default for AntiSpam {
    fn default() -> Self {
        Self {
            enabled: true,
            length: 8,
            chars: "abcdefghijklmnopqrstuvwxyz0123456789".to_owned(),
            format: " [{}]".to_owned(),
            whispers: true,
        }
    }
}

/// The words for each command. The first word of a message picks it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Commands {
    pub pull: Vec<String>,
    pub label: Vec<String>,
    pub forget: Vec<String>,
}

impl Default for Commands {
    fn default() -> Self {
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect();
        Self {
            pull: words(&["pull", "load", "pearl", "tp", "teleport", "warp", "home"]),
            label: words(&["base", "label", "name", "set"]),
            forget: words(&["forget"]),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    Pull,
    Label,
    Forget,
}

impl Commands {
    pub fn word(&self, w: &str) -> Option<Word> {
        let has = |list: &[String]| list.iter().any(|x| x.eq_ignore_ascii_case(w));
        if has(&self.pull) {
            Some(Word::Pull)
        } else if has(&self.label) {
            Some(Word::Label)
        } else if has(&self.forget) {
            Some(Word::Forget)
        } else {
            None
        }
    }
}

impl ChatConfig {
    pub fn check(&self) -> Result<(), String> {
        let a = &self.anti_spam;
        if !(1..=64).contains(&a.length) {
            return Err(format!(
                "chat.anti_spam.length must be 1 to 64, not {}",
                a.length
            ));
        }
        if a.chars.is_empty() || a.chars.chars().any(char::is_whitespace) {
            return Err("chat.anti_spam.chars must be characters without spaces".to_owned());
        }
        if a.format.matches("{}").count() != 1 {
            return Err("chat.anti_spam.format must contain {} once".to_owned());
        }
        if a.format.chars().count() > MAX_TAG_FORMAT {
            return Err(format!(
                "chat.anti_spam.format must be at most {MAX_TAG_FORMAT} characters"
            ));
        }
        let formats = [
            ("whisper_format", self.whisper_format.as_str()),
            ("public_format", self.public_format.as_str()),
            ("anti_spam.format", a.format.as_str()),
            ("anti_spam.chars", a.chars.as_str()),
        ];
        let formats = formats.into_iter().map(|(key, t)| ("", key, t));
        let messages = self.messages.all().map(|(key, t)| ("messages.", key, t));
        let illegal = formats
            .chain(messages)
            .find(|(.., text)| text.contains(illegal_in_chat));
        if let Some((group, key, _)) = illegal {
            return Err(format!(
                "chat.{group}{key} can't contain a line break or \u{a7}: one chat line, no colour codes"
            ));
        }
        // a public answer must never be a command: not by its own start,
        // and not by a message that comes first in it
        if self.public_format.trim_start().starts_with('/') {
            return Err(
                "chat.public_format is said in public chat: it can't start with /".to_owned(),
            );
        }
        if self.public_format.trim_start().starts_with("{message}")
            && let Some((key, _)) = self
                .messages
                .all()
                .find(|(_, t)| t.trim_start().starts_with('/'))
        {
            return Err(format!(
                "chat.messages.{key} starts with / and chat.public_format starts with {{message}}: \
                 a public answer would be a command"
            ));
        }
        if self.prefix.chars().any(char::is_whitespace) {
            return Err("chat.prefix can't contain spaces".to_owned());
        }
        if self.messages.pulled_public.trim_start().starts_with('/') {
            return Err(
                "chat.messages.pulled_public is said in public chat: it can't be a command"
                    .to_owned(),
            );
        }
        if !(0.0..=3600.0).contains(&self.messages.public_after_pull_delay_s) {
            return Err("chat.messages.public_after_pull_delay_s must be 0 to 3600".to_owned());
        }
        if !self.public_format.contains("{message}") {
            return Err("chat.public_format must contain {message}".to_owned());
        }
        if !self.whisper_format.starts_with('/')
            || !self.whisper_format.contains("{player}")
            || !self.whisper_format.contains("{message}")
        {
            return Err(
                "chat.whisper_format must be a command with {player} and {message}, like \"/msg {player} {message}\""
                    .to_owned(),
            );
        }
        let c = &self.commands;
        let all: Vec<&String> = c.pull.iter().chain(&c.label).chain(&c.forget).collect();
        if c.pull.is_empty() || c.label.is_empty() || c.forget.is_empty() {
            return Err("chat.commands: every command needs at least one word".to_owned());
        }
        for (i, w) in all.iter().enumerate() {
            if w.is_empty() || w.chars().any(char::is_whitespace) {
                return Err("chat.commands: each command must be one word".to_owned());
            }
            if all[..i].iter().any(|x| x.eq_ignore_ascii_case(w)) {
                return Err("chat.commands: a word is used twice".to_owned());
            }
        }
        Ok(())
    }

    /// The command part of a public message: `None` unless public commands
    /// are on and the message starts with the prefix.
    pub fn public_command<'a>(&self, content: &'a str) -> Option<&'a str> {
        if !self.public_commands {
            return None;
        }
        content.trim_start().strip_prefix(self.prefix.as_str())
    }

    /// The sender of a plain public line `<Name> text` (or `<[Rank] Name>
    /// text`), when
    /// [`Self::public_system_chat`] is on.
    pub fn system_sender<'a>(&self, text: &'a str) -> Option<&'a str> {
        if !self.public_system_chat {
            return None;
        }
        let mut rest = text.strip_prefix('<')?;
        // a rank before the name: `<[VIP] Bob> text`
        if let Some(after_open) = rest.strip_prefix('[')
            && let Some((rank, after_rank)) = after_open.split_once("] ")
            && !rank.is_empty()
            && !rank.contains(['[', ']', '<', '>'])
        {
            rest = after_rank;
        }
        let (name, after) = rest.split_once("> ")?;
        let ok = (1..=16).contains(&name.len())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        (ok && !after.is_empty()).then_some(name)
    }

    /// A public line of just `text` (no `public_format`), with the
    /// anti-spam tag if it's on, cut to fit one chat message.
    pub fn announce(&self, text: &str) -> String {
        let tag = if self.anti_spam.enabled {
            self.tag()
        } else {
            String::new()
        };
        let room = MAX_CHAT.saturating_sub(tag.chars().count());
        let mut out = String::with_capacity(MAX_CHAT);
        let pushed = push_truncated(&mut out, text, room);
        push_truncated(&mut out, &tag, MAX_CHAT.saturating_sub(pushed));
        out
    }

    /// A new random tag, as `anti_spam.format` places it. One allocation
    /// (the tag): the alphabet is read in place, by byte when it's ASCII.
    fn tag(&self) -> String {
        let a = &self.anti_spam;
        let (before, after) = a.format.split_once("{}").unwrap_or((&a.format, ""));
        let mut tag = String::with_capacity(a.format.len() + a.length * 4);
        tag.push_str(before);
        let mut rng = rand::rng();
        let ascii = a.chars.is_ascii();
        let count = if ascii {
            a.chars.len()
        } else {
            a.chars.chars().count()
        };
        for _ in 0..a.length {
            if count == 0 {
                break;
            }
            let i = rng.random_range(0..count);
            let c = if ascii {
                a.chars.as_bytes().get(i).map(|&b| char::from(b))
            } else {
                a.chars.chars().nth(i)
            };
            tag.extend(c);
        }
        tag.push_str(after);
        tag
    }

    /// The chat line that answers `player` with `text`: a whisper, or a
    /// public message, with the anti-spam tag if it's on. The text is cut so
    /// the whole line fits in one chat message.
    ///
    /// What comes before the message (the whisper command and the player's
    /// name) is never given up for the tag or the text: a whisper that lost
    /// its `/msg player` would be said in public chat.
    pub fn line(&self, player: &str, text: &str, public: bool) -> String {
        let tag = if self.anti_spam.enabled && (public || self.anti_spam.whispers) {
            self.tag()
        } else {
            String::new()
        };
        let format = if public {
            &self.public_format
        } else {
            &self.whisper_format
        };
        let (pre, post) = format.split_once("{message}").unwrap_or((format, ""));
        let mut out = String::with_capacity(MAX_CHAT);
        let mut room = MAX_CHAT;
        room -= push_filled(&mut out, pre, player, room);
        // the tag gets what the start left, the message and the rest what
        // the tag left
        let tag_len = tag.chars().count().min(room);
        room -= tag_len;
        room -= push_truncated(&mut out, text, room);
        push_filled(&mut out, post, player, room);
        push_truncated(&mut out, &tag, tag_len);
        out
    }
}

/// Push `template` with `{player}` filled in, at most `room` chars of it;
/// returns how many were pushed.
fn push_filled(out: &mut String, template: &str, player: &str, room: usize) -> usize {
    let mut left = room;
    for (i, seg) in template.split("{player}").enumerate() {
        if i > 0 {
            left -= push_truncated(out, player, left);
        }
        left -= push_truncated(out, seg, left);
    }
    room - left
}

/// Push at most `room` chars of `text`; returns how many were pushed.
fn push_truncated(out: &mut String, text: &str, room: usize) -> usize {
    let mut taken = 0;
    for c in text.chars().take(room) {
        out.push(c);
        taken += 1;
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_words_and_aliases() {
        let c = Commands::default();
        for w in ["pull", "load", "LOAD", "tp", "home", "pearl"] {
            assert_eq!(c.word(w), Some(Word::Pull), "{w}");
        }
        assert_eq!(c.word("name"), Some(Word::Label));
        assert_eq!(c.word("forget"), Some(Word::Forget));
        assert_eq!(c.word("hello"), None);
    }

    #[test]
    fn checks() {
        assert!(ChatConfig::default().check().is_ok());
        let mut c = ChatConfig::default();
        c.commands.label.push("load".into());
        assert!(c.check().unwrap_err().contains("twice"));
        let mut c = ChatConfig::default();
        c.anti_spam.format = "no tag".into();
        assert!(c.check().is_err());
        let mut c = ChatConfig::default();
        c.anti_spam.length = 0;
        assert!(c.check().is_err());
        let mut c = ChatConfig::default();
        c.commands.pull = vec!["two words".into()];
        assert!(c.check().is_err());
        let c = ChatConfig {
            public_format: "{player}".into(),
            ..Default::default()
        };
        assert!(c.check().is_err());
        let mut c = ChatConfig::default();
        c.messages.pulled_public = " /kill".into();
        assert!(c.check().is_err(), "a public line can't be a command");
        c.messages.public_after_pull_delay_s = -1.0;
        assert!(c.check().is_err(), "a negative delay");
        c.messages.public_after_pull_delay_s = f64::NAN;
        assert!(c.check().is_err());
        c.messages.public_after_pull_delay_s = 2.5;
        c.messages.pulled_public = "Member of divinity has been pulled!".into();
        assert!(c.check().is_ok());
        c.anti_spam.enabled = false;
        assert_eq!(
            c.announce("Member of divinity has been pulled!"),
            "Member of divinity has been pulled!"
        );
        c.anti_spam.enabled = true;
        assert_eq!(c.announce(&"x".repeat(300)).chars().count(), MAX_CHAT);
        let mut c = ChatConfig {
            whisper_format: "msg {player} {message}".into(),
            ..Default::default()
        };
        assert!(c.check().is_err(), "not a command");
        c.whisper_format = "/msg {message}".into();
        assert!(c.check().is_err(), "no player");
    }

    #[test]
    fn templates_are_one_chat_line_and_public_ones_no_command() {
        let bad = |edit: fn(&mut ChatConfig)| {
            let mut c = ChatConfig::default();
            edit(&mut c);
            c.check().unwrap_err()
        };
        // a public answer can't be a command
        assert!(bad(|c| c.public_format = "/kill {message}".into()).contains("public_format"));
        assert!(bad(|c| c.public_format = "  /me {message}".into()).contains("public_format"));
        let e = bad(|c| {
            c.public_format = "{message} ({player})".into();
            c.messages.saved = "/op me".into();
        });
        assert!(e.contains("messages.saved"), "{e}");
        // the same message is fine behind the player's name
        let mut c = ChatConfig::default();
        c.messages.saved = "/op me".into();
        assert!(c.check().is_ok());
        // line breaks and colour codes nowhere
        for illegal in ["a\nb", "a\rb", "\u{a7}cred"] {
            let mut c = ChatConfig::default();
            c.messages.pulled = illegal.into();
            assert!(
                c.check().unwrap_err().contains("messages.pulled"),
                "{illegal:?}"
            );
            let mut c = ChatConfig::default();
            c.messages.reasons.stuck = illegal.into();
            let e = c.check().unwrap_err();
            assert!(e.contains("messages.reasons.stuck"), "{e}");
            let c = ChatConfig {
                whisper_format: format!("/msg {{player}} {illegal}{{message}}"),
                ..Default::default()
            };
            assert!(c.check().unwrap_err().contains("whisper_format"));
            let c = ChatConfig {
                public_format: format!("{{player}}{illegal}{{message}}"),
                ..Default::default()
            };
            assert!(c.check().unwrap_err().contains("public_format"));
            let mut c = ChatConfig::default();
            c.anti_spam.format = format!("{illegal}{{}}");
            assert!(c.check().unwrap_err().contains("anti_spam.format"));
        }
        let mut c = ChatConfig::default();
        c.anti_spam.chars = "ab\u{a7}".into();
        assert!(c.check().unwrap_err().contains("anti_spam.chars"));
        // a tag format is short
        let mut c = ChatConfig::default();
        c.anti_spam.format = format!("{}{{}}", "z".repeat(MAX_TAG_FORMAT));
        assert!(c.check().unwrap_err().contains("anti_spam.format"));
    }

    #[test]
    fn targets_and_whisper_format() {
        let d = ChatConfig::default();
        assert_eq!(
            (d.reply_to, d.notify_to),
            (Target::Whisper, Target::Whisper)
        );
        let d: ChatConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(
            (d.reply_to, d.notify_to),
            (Target::Whisper, Target::Whisper)
        );
        let c: ChatConfig = serde_json::from_str(
            r#"{"reply_to": "public", "notify_to": "whisper", "whisper_format": "/w {player} {message}",
                "messages": {"saved": "saved!", "reasons": {"stuck": "lag"}}}"#,
        )
        .unwrap();
        assert_eq!((c.reply_to, c.notify_to), (Target::Public, Target::Whisper));
        assert!(c.anti_spam.enabled, "tagged by default");
        let mut c = c;
        c.anti_spam.enabled = false;
        assert_eq!(c.line("8th", "hi", false), "/w 8th hi");
        assert_eq!(c.messages.saved, "saved!");
        assert_eq!(c.messages.reasons.stuck, "lag");
        assert_eq!(c.messages.pulled, "pulled");
        assert!(serde_json::from_str::<ChatConfig>(r#"{"reply_to": "loud"}"#).is_err());
        assert!(serde_json::from_str::<ChatConfig>(r#"{"messages": {"savd": ""}}"#).is_err());
    }

    #[test]
    fn the_public_line_delay_defaults_to_none() {
        assert_eq!(
            ChatConfig::default().messages.public_after_pull_delay_s,
            0.0
        );
        let c: ChatConfig =
            serde_json::from_str(r#"{"messages": {"public_after_pull_delay_s": 1.5}}"#).unwrap();
        assert_eq!(c.messages.public_after_pull_delay_s, 1.5);
        assert!(c.check().is_ok());
    }

    #[test]
    fn more_whisper_forms_come_from_system_lines_only() {
        let heard = |l: &str| split(&ChatPacket::new(l));
        let said = |n: &str, t: &str| (Some(n.to_owned()), t.to_owned(), false);
        assert_eq!(heard("Bob -> me: load base"), said("Bob", "load base"));
        assert_eq!(heard("Bob_1 whispered to you: load"), said("Bob_1", "load"));
        // the library's own forms are untouched
        assert_eq!(heard("Bob whispers: load"), said("Bob", "load"));
        // not a whisper: public chat, a longer name, no text, other words
        for bad in [
            "<Eve> Bob -> me: load",
            "[Eve] Bob -> me: load",
            "Bob -> me: ",
            "Bob -> you: load",
            "ABCDEFGHIJKLMNOPQ -> me: load",
            "x Bob -> me: load",
            "Bob  -> me: load",
            "-> me: load",
        ] {
            let (name, _, public) = heard(bad);
            assert!(name.as_deref() != Some("Bob") || public, "{bad}");
            assert!(!name.as_deref().is_some_and(|n| n.len() > 16), "{bad}");
        }
        assert_eq!(heard("<Eve> Bob -> me: load").0.as_deref(), Some("Eve"));
        assert_eq!(heard("hello").0, None);
    }

    #[test]
    fn plain_public_lines_only_with_the_switch() {
        let mut c = ChatConfig::default();
        assert_eq!(c.system_sender("<Bob> load base"), None, "off by default");
        c.public_system_chat = true;
        assert_eq!(c.system_sender("<Bob> load base"), Some("Bob"));
        assert_eq!(c.system_sender("<Bob_2> x"), Some("Bob_2"));
        assert_eq!(c.system_sender("<[VIP] Bob> load"), Some("Bob"));
        assert_eq!(
            c.system_sender("<[Owner] [VIP] Bob> load"),
            None,
            "one rank only"
        );
        for bad in [
            "Bob: load",
            "<Bo b> load",
            "<> load",
            "<Bob>load",
            "<Bob> ",
            "[Admin] <Bob> load",
            " <Bob> load",
            "<[VIP]Bob> load",
            "<[VIP] > load",
            "<[VIP] Bo b> load",
            "<ABCDEFGHIJKLMNOPQ> load",
        ] {
            assert_eq!(c.system_sender(bad), None, "{bad}");
        }
    }

    #[test]
    fn public_commands_need_the_switch_and_prefix() {
        let mut c = ChatConfig::default();
        assert_eq!(c.public_command("load base"), None, "off by default");
        c.public_commands = true;
        assert_eq!(c.public_command("load base"), Some("load base"));
        c.prefix = "!".into();
        assert_eq!(c.public_command("load base"), None);
        assert_eq!(c.public_command("!load base"), Some("load base"));
    }

    #[test]
    fn lines_with_and_without_the_tag() {
        let mut c = ChatConfig::default();
        c.anti_spam.enabled = false;
        assert_eq!(c.line("8th", "on my way", false), "/msg 8th on my way");
        assert_eq!(c.line("8th", "on my way", true), "8th, on my way");
        c.anti_spam.enabled = true;
        c.anti_spam.format = " {{}}".into();
        let line = c.line("8th", "on my way", true);
        let tag = line
            .strip_prefix("8th, on my way {")
            .unwrap()
            .strip_suffix('}')
            .unwrap();
        assert_eq!(tag.len(), 8);
        assert!(tag.chars().all(|ch| c.anti_spam.chars.contains(ch)));
        assert_ne!(c.line("8th", "x", true), c.line("8th", "x", true), "random");
        c.anti_spam.whispers = false;
        assert_eq!(c.line("8th", "hi", false), "/msg 8th hi");
    }

    #[test]
    fn long_lines_fit_one_message() {
        let mut c = ChatConfig::default();
        c.anti_spam.enabled = true;
        let line = c.line("8th", &"x".repeat(400), true);
        assert_eq!(line.chars().count(), MAX_CHAT);
        assert!(line.ends_with(']'), "the tag survives the cut");
    }

    /// However long the tag, the message or the player's name: a whisper
    /// stays a whisper to that player. (A tag that took the whole line used
    /// to leave no room for `/msg player`, and the line went to public
    /// chat.)
    #[test]
    fn a_whisper_never_loses_its_command() {
        let mut c = ChatConfig::default();
        c.anti_spam.enabled = true;
        c.anti_spam.format = format!("{}[{{}}]", "z".repeat(300));
        let line = c.line("8th", "pearl saved", false);
        assert!(line.starts_with("/msg 8th "), "{line}");
        assert_eq!(line.chars().count(), MAX_CHAT);
        // a tag that fits is whole, and the text gives way to it
        c.anti_spam.format = " [{}]".into();
        let line = c.line("8th", &"x".repeat(400), false);
        assert!(
            line.starts_with("/msg 8th xxx") && line.ends_with(']'),
            "{line}"
        );
        assert_eq!(line.chars().count(), MAX_CHAT);
        let tag = line.rsplit_once(" [").unwrap().1;
        assert_eq!(tag.len(), 8 + 1, "the whole tag");
        // a non-ASCII alphabet works the same
        c.anti_spam.chars = "åéîøü".into();
        c.anti_spam.length = 5;
        let line = c.line("8th", "hi", false);
        let tag = line.strip_prefix("/msg 8th hi [").unwrap();
        let tag = tag.strip_suffix(']').unwrap();
        assert_eq!(tag.chars().count(), 5);
        assert!(tag.chars().all(|ch| c.anti_spam.chars.contains(ch)));
    }

    #[test]
    fn over_long_templates_still_fit_one_message() {
        let mut c = ChatConfig {
            public_format: format!("{}{{player}} {{message}}", "x".repeat(300)),
            ..Default::default()
        };
        assert!(c.line("8th", "hi", true).chars().count() <= MAX_CHAT);
        c.public_format = "{player}{player}{player}{player}{message}".into();
        assert!(c.line(&"p".repeat(200), "hi", true).chars().count() <= MAX_CHAT);
        c.whisper_format = format!("/msg {{player}} {}", "y".repeat(300)) + "{message}";
        assert!(c.line("8th", "hi", false).chars().count() <= MAX_CHAT);
        c.anti_spam.enabled = true;
        c.anti_spam.format = format!("{}[{{}}]", "z".repeat(300));
        assert!(c.line("8th", "hi", true).chars().count() <= MAX_CHAT);
        assert!(c.announce("hi").chars().count() <= MAX_CHAT);
    }

    #[test]
    fn control_chars_rejected_in_templates() {
        for bad in ['\0', '\t', '\x1b', '\x7f', '\n', '\r', '§'] {
            let mut c = ChatConfig::default();
            c.whisper_format = format!("/msg {{player}} {{message}}{bad}");
            assert!(c.check().is_err(), "{bad:?}");
            let mut c = ChatConfig::default();
            c.public_format = format!("{{message}}{bad}");
            assert!(c.check().is_err(), "{bad:?}");
            let mut c = ChatConfig::default();
            c.anti_spam.format = format!("{bad}{{}}");
            assert!(c.check().is_err(), "{bad:?}");
            let mut c = ChatConfig::default();
            c.anti_spam.chars = format!("ab{bad}");
            assert!(c.check().is_err(), "{bad:?}");
            let mut c = ChatConfig::default();
            c.messages.saved = format!("saved{bad}");
            assert!(c.check().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn system_sender_rejects_empty_or_injected_ranks() {
        let mut c = ChatConfig::default();
        c.public_system_chat = true;
        assert_eq!(c.system_sender("<[Notice> foo] Bob> load"), None);
        assert_eq!(c.system_sender("<[] Bob> load"), None);
        assert_eq!(c.system_sender("<[VIP] Bob> load"), Some("Bob"));
    }

    #[test]
    fn overlay_system_chat_ignores_extra_whisper_forms() {
        let overlay = |text: &str| {
            let pkt = ChatPacket::System(
                azalea::protocol::packets::game::ClientboundSystemChat {
                    content: text.into(),
                    overlay: true,
                }
                .into(),
            );
            split(&pkt)
        };
        assert_eq!(overlay("Bob -> me: load").0, None);
        assert_eq!(overlay("Bob whispers: load").0, None);
    }

    #[test]
    fn multibyte_lines_truncate_cleanly_to_max_chat() {
        let mut c = ChatConfig::default();
        c.anti_spam.enabled = true;
        let line = c.line("ééé", &"😀".repeat(400), false);
        assert!(line.chars().count() <= MAX_CHAT);
        assert!(line.starts_with("/msg ééé "));
    }
}
