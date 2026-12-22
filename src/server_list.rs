//! What the attach listener shows in a client's server list, like
//! ZenithProxy does: the bot's name, how long it's been online, and while
//! the server holds it in a queue (2b2t) its position, an ETA and the time
//! queued; the icon is the bot's face.

use std::{
    collections::VecDeque,
    io::Cursor,
    time::{Duration, Instant},
};

use base64::Engine;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ServerListConfig {
    /// While the bot is in game. `§` colour codes work, `\n` starts the
    /// second line. Placeholders: `{name}`, `{online}`, `{pilot}`.
    pub motd_game: String,
    /// While the bot waits in a queue. Also `{position}`, `{eta}` and
    /// `{queued}`.
    pub motd_queue: String,
    /// While the bot is offline (reconnecting). `{name}`.
    pub motd_offline: String,
    /// `"head"` (the bot's face from its skin), `"none"`, or the path of a
    /// 64x64 PNG.
    pub icon: String,
}

impl Default for ServerListConfig {
    fn default() -> Self {
        Self {
            motd_game: "§8[§b{name}§8] §aIn game §8| §7online §f{online}\n§7pilot: §f{pilot}"
                .to_owned(),
            motd_queue: "§8[§b{name}§8] §eIn queue §f{position} §8| §7ETA §f{eta}\n§7queued §f{queued} §8| §7online §f{online}"
                .to_owned(),
            motd_offline: "§8[§b{name}§8] §cOffline §8| §7reconnecting".to_owned(),
            icon: "head".to_owned(),
        }
    }
}

/// How long a queue position stays believable without an update: after
/// that the bot counts as in game (the server stopped saying it queues).
const QUEUE_STALE: Duration = Duration::from_secs(90);
/// After a login that follows an earlier queue, the bot isn't in game until
/// the queue is told, or this long: the queue's text comes a moment after
/// the login.
const QUEUE_GRACE: Duration = Duration::from_secs(30);
/// Positions older than this don't count for the ETA.
const ETA_WINDOW: Duration = Duration::from_secs(20 * 60);
/// The most positions kept for the ETA, whatever a server sends: only the
/// oldest and the newest are read, so the oldest ones go first.
const MAX_SAMPLES: usize = 256;

#[derive(Debug, Default)]
pub struct Session {
    connected_at: Option<Instant>,
    queue: Option<Queue>,
    /// The server made this bot wait in a queue since the program started:
    /// a restart costs the wait again (2b2t without priority).
    had_queue: bool,
    /// Until when a login that follows a queue waits for the queue's text.
    grace_until: Option<Instant>,
    /// The queue's position came in the tab list header: a header with no
    /// position then ends it (one that came in chat or the action bar is
    /// not the tab list's to end).
    tab_queue: bool,
}

#[derive(Debug)]
struct Queue {
    since: Instant,
    position: u32,
    last_update: Instant,
    samples: VecDeque<(Instant, u32)>,
}

pub enum Phase {
    Offline,
    Queue {
        position: u32,
        eta: Option<Duration>,
        queued: Duration,
        online: Duration,
    },
    Game {
        online: Duration,
    },
}

/// What a MOTD shows of a [`Phase`]: two phases that show the same give
/// the same text, so it needn't be written (or set) again.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    kind: u8,
    position: u32,
    /// Online time, queued time and ETA, each cut to its [`step`].
    times: [Option<u64>; 3],
}

/// `d` in seconds, cut to the step [`short`] writes it in (seconds under
/// an hour, minutes under a day, hours after): durations with the same
/// step read the same.
fn step(d: Duration) -> u64 {
    let s = d.as_secs();
    match s {
        0..3600 => s,
        3600..86400 => s - s % 60,
        _ => s - s % 3600,
    }
}

impl Phase {
    /// What [`ServerListConfig::motd`] shows of this phase.
    pub fn shown(&self) -> Shown {
        let (kind, position, times) = match *self {
            Phase::Offline => (0, 0, [None; 3]),
            Phase::Game { online } => (1, 0, [Some(online), None, None]),
            Phase::Queue {
                position,
                eta,
                queued,
                online,
            } => (2, position, [Some(online), Some(queued), eta]),
        };
        Shown {
            kind,
            position,
            times: times.map(|t| t.map(step)),
        }
    }
}

impl Session {
    pub fn connected(&mut self, now: Instant) {
        self.connected_at.get_or_insert(now);
    }

    /// The login: if the server queued this bot before, it probably does
    /// again, so for a moment the bot isn't counted as in game.
    pub fn logged_in(&mut self, now: Instant) {
        self.connected(now);
        self.grace_until = self.had_queue.then(|| now + QUEUE_GRACE);
    }

    pub fn disconnected(&mut self) {
        *self = Self {
            had_queue: self.had_queue,
            ..Self::default()
        };
    }

    /// Whether the bot is in the game itself: online, in no queue (however
    /// long it was silent) and past the wait for a queue's first text.
    pub fn in_game(&self, now: Instant) -> bool {
        self.connected_at.is_some()
            && self.queue.is_none()
            && self.grace_until.is_none_or(|t| now >= t)
    }

    /// Whether the server has queued this bot since the program started.
    pub fn had_queue(&self) -> bool {
        self.had_queue
    }

    /// A chat line or tab list header: queue positions in it count, and
    /// 2b2t's "Connected to the server" ends the queue.
    #[cfg(test)]
    pub fn on_text(&mut self, text: &str, now: Instant) {
        self.on_text_with(text, now, queue_position(text));
    }

    pub fn on_text_with(&mut self, text: &str, now: Instant, position: Option<u32>) {
        if let Some(position) = position {
            self.connected(now);
            self.had_queue = true;
            let q = self.queue.get_or_insert_with(|| Queue {
                since: now,
                position,
                last_update: now,
                samples: VecDeque::new(),
            });
            q.position = position;
            q.last_update = now;
            self.tab_queue = false;
            if q.samples.back().is_none_or(|&(_, p)| p != position) {
                q.samples.push_back((now, position));
            }
            while q.samples.len() > MAX_SAMPLES
                || q.samples
                    .front()
                    .is_some_and(|&(t, _)| now.saturating_duration_since(t) > ETA_WINDOW)
            {
                q.samples.pop_front();
            }
        } else if text.contains("Connected to the server") {
            self.leave_queue();
            self.grace_until = None;
        }
    }

    /// [`Self::on_text_with`] for a tab list header and footer.
    pub fn on_tab_text(&mut self, text: &str, now: Instant, position: Option<u32>) {
        self.on_text_with(text, now, position);
        if position.is_some() {
            self.tab_queue = true;
        }
    }

    /// A tab list with no position in it: the queue it showed is over.
    pub fn plain_tab(&mut self) {
        if self.tab_queue {
            self.leave_queue();
        }
    }

    /// The server no longer says it queues this bot (a new world, a tab
    /// list header with no position).
    pub fn leave_queue(&mut self) {
        self.queue = None;
        self.tab_queue = false;
    }

    pub fn phase(&self, now: Instant) -> Phase {
        let Some(connected) = self.connected_at else {
            return Phase::Offline;
        };
        let online = now.saturating_duration_since(connected);
        match &self.queue {
            Some(q) if now.saturating_duration_since(q.last_update) <= QUEUE_STALE => Phase::Queue {
                position: q.position,
                eta: q.eta(),
                queued: now.saturating_duration_since(q.since),
                online,
            },
            _ => Phase::Game { online },
        }
    }
}

impl Queue {
    /// From how fast the position went down over the last 20 minutes.
    fn eta(&self) -> Option<Duration> {
        let &(t0, p0) = self.samples.front()?;
        let &(t1, p1) = self.samples.back()?;
        let secs = t1.saturating_duration_since(t0).as_secs_f64();
        if p1 >= p0 || secs < 30.0 {
            return None;
        }
        let per_sec = f64::from(p0 - p1) / secs;
        Duration::try_from_secs_f64(f64::from(self.position) / per_sec).ok()
    }
}

/// The number after "position in queue" (2b2t says `Position in queue: 42`,
/// in chat, the action bar and the tab list header), any case. Formatting
/// codes (`§6`, `§l`) between the words and the number are skipped, however
/// many: the `6` of `§6` is a colour, not a digit of the position.
pub fn queue_position(text: &str) -> Option<u32> {
    // every chat line, action bar and tab list header comes here: no copies
    const KEY: &[u8] = b"position in queue";
    /// The most characters, formatting codes aside, between the words and
    /// the number (`: `, ` is `).
    const MAX_BETWEEN: usize = 8;
    let mut offset = 0;
    while let Some(rel) = text.as_bytes().get(offset..)?.windows(KEY.len()).position(|w| {
        matches!(w.first(), Some(b'p' | b'P')) && w.eq_ignore_ascii_case(KEY)
    }) {
        let start = offset + rel + KEY.len();
        offset = start;
        // the key is ASCII, so its end is a character boundary
        let mut rest = text.get(start..)?.chars();
        let mut between = 0;
        let first = loop {
            match rest.next() {
                None => return None,
                // a formatting code is the sign and the one character after it
                Some('§') => {
                    rest.next();
                }
                Some(c) if c.is_ascii_digit() => break Some(c),
                Some(_) if between == MAX_BETWEEN => break None,
                Some(_) => between += 1,
            }
        };
        let Some(first) = first else {
            continue;
        };
        let mut position = first.to_digit(10)?;
        for digit in rest.map_while(|c| c.to_digit(10)) {
            position = position.checked_mul(10)?.checked_add(digit)?;
        }
        return Some(position);
    }
    None
}

/// `3d 4h`, `1h 2m`, `5m 6s`, `7s`.
pub fn short(d: Duration) -> String {
    let s = d.as_secs();
    let (days, h, m, sec) = (s / 86400, s / 3600 % 24, s / 60 % 60, s % 60);
    match () {
        () if days > 0 => format!("{days}d {h}h"),
        () if h > 0 => format!("{h}h {m}m"),
        () if m > 0 => format!("{m}m {sec}s"),
        () => format!("{sec}s"),
    }
}

impl ServerListConfig {
    pub fn motd(&self, phase: &Phase, name: &str, pilot: Option<&str>) -> String {
        let pilot = pilot.unwrap_or("nobody");
        let fill = |t: &str| {
            t.replace("{name}", name)
                .replace("{pilot}", pilot)
                .replace("\\n", "\n")
        };
        match phase {
            Phase::Offline => fill(&self.motd_offline),
            Phase::Game { online } => fill(&self.motd_game).replace("{online}", &short(*online)),
            Phase::Queue {
                position,
                eta,
                queued,
                online,
            } => fill(&self.motd_queue)
                .replace("{position}", &position.to_string())
                .replace("{eta}", &eta.map_or_else(|| "?".to_owned(), short))
                .replace("{queued}", &short(*queued))
                .replace("{online}", &short(*online)),
        }
    }

    /// `icon_file`: also read the icon file.
    pub fn check(&self, icon_file: bool) -> Result<(), String> {
        match self.icon.as_str() {
            "head" | "none" => Ok(()),
            _ if !icon_file => Ok(()),
            path => icon_from_file(path)
                .map(|_| ())
                .map_err(|e| format!("attach.server_list.icon: {e}")),
        }
    }
}

type Rgba = [u8; 4];

/// The skin URL in a profile's base64 `textures` property, if it's on
/// Mojang's texture server (no other host is fetched).
pub fn skin_url(textures: &str) -> Option<String> {
    let json = base64::engine::general_purpose::STANDARD
        .decode(textures)
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&json).ok()?;
    let url = v["textures"]["SKIN"]["url"].as_str()?;
    let path = url
        .strip_prefix("http://textures.minecraft.net/")
        .or_else(|| url.strip_prefix("https://textures.minecraft.net/"))?;
    Some(format!("https://textures.minecraft.net/{path}"))
}

/// The icon as a `data:` URL: the face from the skin at `skin_url` (with
/// its hat layer), or Steve's when there's no skin or it can't be read.
pub async fn head_icon(skin_url: Option<String>) -> String {
    let mut face = None;
    if let Some(url) = skin_url {
        match fetch(&url).await {
            Ok(png) => face = face_from_skin(&png),
            Err(e) => println!("server list icon: can't fetch the skin: {e}"),
        }
    }
    data_url(&encode(&face.unwrap_or_else(steve)))
}

/// The largest skin PNG fetched.
const MAX_SKIN: usize = 256 * 1024;

async fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let mut r = crate::webhook::http_client()
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!("HTTP {}", r.status()));
    }
    // read in pieces, so a huge answer is cut off instead of held whole
    let mut bytes = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.to_string())? {
        if bytes.len() + chunk.len() > MAX_SKIN {
            return Err("the skin is too big".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// RGBA pixels of a PNG, with its width and height.
fn decode(png_bytes: &[u8]) -> Result<(Vec<Rgba>, u32, u32), String> {
    let mut d = png::Decoder::new_with_limits(
        Cursor::new(png_bytes),
        png::Limits {
            bytes: 8 * 1024 * 1024,
        },
    );
    d.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = d.read_info().map_err(|e| e.to_string())?;
    let (w, h) = (reader.info().width, reader.info().height);
    if w > 1024 || h > 1024 {
        return Err("the image is too big".to_owned());
    }
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.width != w || info.height != h {
        return Err("animated/subframe PNG not supported".to_owned());
    }
    let buf = &buf[..info.buffer_size()];
    let px: Vec<Rgba> = match info.color_type {
        png::ColorType::Rgba => buf.as_chunks::<4>().0.to_vec(),
        png::ColorType::Rgb => buf
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => buf.iter().map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("unexpected indexed image".to_owned()),
    };
    if px.len() != (w as usize).saturating_mul(h as usize) {
        return Err("image pixel count mismatch".to_owned());
    }
    Ok((px, w, h))
}

/// The 8x8 face (front of the head, with the hat layer over it) of a 64x64
/// or 64x32 skin.
fn face_from_skin(png_bytes: &[u8]) -> Option<[Rgba; 64]> {
    let (px, w, h) = decode(png_bytes).ok()?;
    if w != 64 || (h != 64 && h != 32) {
        return None;
    }
    let at = |x: u32, y: u32| px[(y * w + x) as usize];
    let mut face = [[0; 4]; 64];
    for y in 0..8 {
        for x in 0..8 {
            let base = at(8 + x, 8 + y);
            let hat = at(40 + x, 8 + y);
            let a = u16::from(hat[3]);
            let mix = |b: u8, t: u8| ((u16::from(t) * a + u16::from(b) * (255 - a)) / 255) as u8;
            face[(y * 8 + x) as usize] = [
                mix(base[0], hat[0]),
                mix(base[1], hat[1]),
                mix(base[2], hat[2]),
                255,
            ];
        }
    }
    Some(face)
}

/// Steve's face, for accounts without a skin (offline mode).
fn steve() -> [Rgba; 64] {
    const H: Rgba = [0x2f, 0x1f, 0x0f, 255]; // hair
    const S: Rgba = [0xb4, 0x84, 0x6d, 255]; // skin
    const D: Rgba = [0x9c, 0x69, 0x4c, 255]; // darker skin
    const W: Rgba = [0xff, 0xff, 0xff, 255]; // eye white
    const E: Rgba = [0x52, 0x3d, 0x89, 255]; // eye
    const N: Rgba = [0x6a, 0x40, 0x30, 255]; // nose, mouth
    const B: Rgba = [0x41, 0x23, 0x13, 255]; // beard
    [
        H, H, H, H, H, H, H, H, //
        H, H, H, H, H, H, H, H, //
        H, S, S, S, S, S, S, H, //
        S, S, S, S, S, S, S, S, //
        S, W, E, S, S, E, W, S, //
        D, S, S, N, N, S, S, D, //
        S, S, B, N, N, B, S, S, //
        S, S, B, B, B, B, S, S, //
    ]
}

/// A 64x64 PNG of an 8x8 face, each pixel 8x8.
fn encode(face: &[Rgba; 64]) -> Vec<u8> {
    let mut data = Vec::with_capacity(64 * 64 * 4);
    for y in 0..64 {
        for x in 0..64 {
            data.extend_from_slice(&face[(y / 8) * 8 + x / 8]);
        }
    }
    let mut out = Vec::new();
    let mut e = png::Encoder::new(&mut out, 64, 64);
    e.set_color(png::ColorType::Rgba);
    e.set_depth(png::BitDepth::Eight);
    let mut w = e.write_header().expect("PNG header to a Vec");
    w.write_image_data(&data).expect("PNG data to a Vec");
    drop(w);
    out
}

fn data_url(png_bytes: &[u8]) -> String {
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png_bytes)
    )
}

/// The icon from a 64x64 PNG file, as a `data:` URL.
pub fn icon_from_file(path: &str) -> Result<String, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("can't read {path}: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_SKIN as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("can't read {path}: {e}"))?;
    if bytes.len() > MAX_SKIN {
        return Err(format!("{path} is too big (at most {MAX_SKIN} bytes)"));
    }
    let (_, w, h) = decode(&bytes).map_err(|e| format!("{path} isn't a PNG: {e}"))?;
    if (w, h) != (64, 64) {
        return Err(format!("{path} is {w}x{h}, the server list needs 64x64"));
    }
    Ok(data_url(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The MOTD is only written again when it would read differently:
    /// every second in the first hour, every minute after it.
    #[test]
    fn phases_that_read_the_same_show_the_same() {
        let cfg = ServerListConfig::default();
        let game = |s| Phase::Game {
            online: Duration::from_secs(s),
        };
        let queue = |position, s| Phase::Queue {
            position,
            eta: Some(Duration::from_secs(s * 2)),
            queued: Duration::from_secs(s),
            online: Duration::from_secs(s),
        };
        let mut phases = vec![Phase::Offline];
        for s in [
            0, 1, 59, 60, 3599, 3600, 3601, 3659, 3660, 86399, 86400, 86401, 90000,
        ] {
            phases.push(game(s));
            phases.push(queue(7, s));
            phases.push(queue(8, s));
        }
        // a MOTD with every placeholder: equal keys must mean equal text
        let all = ServerListConfig {
            motd_game: "{name} {pilot} {online}".into(),
            motd_queue: "{name} {position} {eta} {queued} {online}".into(),
            ..cfg
        };
        let mut same_key_pairs = 0;
        for a in &phases {
            for b in &phases {
                let same_text = all.motd(a, "Bot", None) == all.motd(b, "Bot", None);
                assert_eq!(a.shown() == b.shown(), same_text);
                same_key_pairs += usize::from(a.shown() == b.shown());
            }
        }
        // some different times do read the same (3600 s and 3601 s)
        assert!(same_key_pairs > phases.len());
        assert_eq!(game(3600).shown(), game(3659).shown());
        assert_ne!(game(3599).shown(), game(3600).shown());
    }

    #[test]
    fn a_world_or_plain_header_ends_the_queue() {
        let (mut s, t) = (Session::default(), Instant::now());
        s.connected(t);
        s.on_text("Position in queue: 5", t);
        assert!(matches!(s.phase(t), Phase::Queue { .. }));
        s.leave_queue();
        assert!(matches!(s.phase(t), Phase::Game { .. }));
        assert!(s.had_queue(), "the wait is still remembered");
    }

    #[test]
    fn a_login_after_a_queue_is_not_in_game_for_a_moment() {
        let (mut s, t) = (Session::default(), Instant::now());
        s.logged_in(t);
        assert!(s.in_game(t), "no queue seen yet");
        s.on_text("Position in queue: 5", t);
        s.disconnected();
        s.logged_in(t);
        assert!(!s.in_game(t));
        assert!(!s.in_game(t + QUEUE_GRACE - Duration::from_secs(1)));
        assert!(s.in_game(t + QUEUE_GRACE), "no queue came");
    }

    #[test]
    fn a_silent_queue_still_is_no_game() {
        let (mut s, t) = (Session::default(), Instant::now());
        s.logged_in(t);
        s.on_text("Position in queue: 1", t);
        let later = t + QUEUE_STALE * 10;
        assert!(matches!(s.phase(later), Phase::Game { .. }));
        assert!(!s.in_game(later), "waiting at the front for minutes");
        s.on_text("Position in queue: 1", later + Duration::from_secs(5));
        assert!(matches!(s.phase(later + Duration::from_secs(5)), Phase::Queue { queued, .. } if queued >= QUEUE_STALE * 10));
        s.on_text("Connected to the server.", later);
        assert!(s.in_game(later));
    }

    #[test]
    fn a_plain_tab_ends_only_a_tab_queue() {
        let (mut s, t) = (Session::default(), Instant::now());
        s.logged_in(t);
        s.on_text("Position in queue: 5", t);
        s.plain_tab();
        assert!(!s.in_game(t), "the chat's queue stays");
        s.on_tab_text("Position in queue: 4", t, Some(4));
        s.plain_tab();
        assert!(s.in_game(t));
    }

    #[test]
    fn queue_positions() {
        assert_eq!(queue_position("Position in queue: 512"), Some(512));
        assert_eq!(queue_position("§6Position in queue: §l42"), Some(42));
        assert_eq!(
            queue_position("2b2t is full\nposition in queue: 7\nETA"),
            Some(7)
        );
        assert_eq!(queue_position("hello"), None);
        assert_eq!(queue_position("POSITION IN QUEUE:\u{a7}l 9 left"), Some(9));
        assert_eq!(queue_position("Position in queue: 99999999999"), None);
        assert_eq!(queue_position("é position in queue: 3"), Some(3));
        assert_eq!(
            queue_position("position in queue unknown, try 5 minutes later"),
            None
        );
    }

    /// A colour code's own character is never part of the number, and any
    /// number of codes may come before it.
    #[test]
    fn queue_positions_skip_formatting_codes() {
        assert_eq!(queue_position("Position in queue: §642"), Some(42));
        assert_eq!(queue_position("Position in queue§6§l§n: 42"), Some(42));
        assert_eq!(queue_position("Position in queue: §6§l§n§o§k§r7"), Some(7));
        assert_eq!(queue_position("§6Position in queue: §l42§r left"), Some(42));
        // a code ends the number too
        assert_eq!(queue_position("Position in queue: 4§62"), Some(4));
        // only codes, no number; a code cut off at the end
        assert_eq!(queue_position("Position in queue: §6§l"), None);
        assert_eq!(queue_position("Position in queue: §"), None);
        // still at most 8 other characters in between
        assert_eq!(
            queue_position("Position in queue 12345678 9"),
            Some(12345678)
        );
        assert_eq!(queue_position("Position in queue: §a(about) 9"), None);
        assert_eq!(
            queue_position("Position in queue: 4294967295"),
            Some(u32::MAX)
        );
        assert_eq!(queue_position("Position in queue: 4294967296"), None);
    }

    #[test]
    fn queue_samples_are_capped() {
        let t = Instant::now();
        let mut s = Session::default();
        // a position that changes with every line, all inside the window
        for i in 0..(MAX_SAMPLES as u32 * 3) {
            let now = t + Duration::from_millis(u64::from(i));
            s.on_text_with("", now, Some(1_000_000 - i));
        }
        let q = s.queue.as_ref().unwrap();
        assert_eq!(q.samples.len(), MAX_SAMPLES);
        assert_eq!(q.samples.back().map(|s| s.1), Some(1_000_000 - 767));
        assert_eq!(q.position, 1_000_000 - 767);
    }

    #[test]
    fn phases_and_eta() {
        let t = Instant::now();
        let mut s = Session::default();
        assert!(matches!(s.phase(t), Phase::Offline));
        s.connected(t);
        assert!(!s.had_queue());
        assert!(matches!(s.phase(t), Phase::Game { .. }));
        s.on_text("Position in queue: 100", t);
        s.on_text("Position in queue: 90", t + Duration::from_secs(60));
        let Phase::Queue {
            position,
            eta,
            queued,
            ..
        } = s.phase(t + Duration::from_secs(60))
        else {
            panic!("in queue");
        };
        assert_eq!(position, 90);
        // 10 per minute: 9 minutes for 90
        assert_eq!(eta, Some(Duration::from_secs(540)));
        assert_eq!(queued, Duration::from_secs(60));
        s.on_text("Connected to the server.", t + Duration::from_secs(70));
        assert!(matches!(
            s.phase(t + Duration::from_secs(70)),
            Phase::Game { .. }
        ));
        // a queue that stops talking ends too
        s.on_text("Position in queue: 5", t + Duration::from_secs(80));
        assert!(matches!(
            s.phase(t + Duration::from_secs(200)),
            Phase::Game { .. }
        ));
        s.disconnected();
        assert!(matches!(s.phase(t), Phase::Offline));
        // a reconnect queues again, so the next restart would cost a wait
        assert!(s.had_queue());
    }

    #[test]
    fn motd_lines() {
        let c = ServerListConfig::default();
        let game = Phase::Game {
            online: Duration::from_secs(3725),
        };
        assert_eq!(
            c.motd(&game, "PearlBot", None),
            "§8[§bPearlBot§8] §aIn game §8| §7online §f1h 2m\n§7pilot: §fnobody"
        );
        let q = Phase::Queue {
            position: 42,
            eta: None,
            queued: Duration::from_secs(65),
            online: Duration::from_secs(70),
        };
        assert!(
            c.motd(&q, "B", Some("8th"))
                .contains("§eIn queue §f42 §8| §7ETA §f?")
        );
        assert!(c.motd(&Phase::Offline, "B", None).contains("Offline"));
        assert_eq!(short(Duration::from_secs(7)), "7s");
        assert_eq!(short(Duration::from_secs(90_000)), "1d 1h");
    }

    #[test]
    fn icons() {
        let steve_png = encode(&steve());
        let (px, w, h) = decode(&steve_png).unwrap();
        assert_eq!((w, h, px.len()), (64, 64, 4096));
        assert_eq!(px[0], steve()[0]);
        // a skin: face red, hat layer half-transparent blue over its top-left
        let mut skin = vec![[0u8; 4]; 64 * 64];
        for y in 8..16 {
            for x in 8..16 {
                skin[y * 64 + x] = [255, 0, 0, 255];
            }
        }
        skin[8 * 64 + 40] = [0, 0, 255, 255];
        let mut bytes = Vec::new();
        let mut e = png::Encoder::new(&mut bytes, 64, 64);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.write_header()
            .unwrap()
            .write_image_data(&skin.concat())
            .unwrap();
        let face = face_from_skin(&bytes).unwrap();
        assert_eq!(face[0], [0, 0, 255, 255], "the hat covers it");
        assert_eq!(face[1], [255, 0, 0, 255]);
        assert!(face_from_skin(b"not a png").is_none());
        let textures = base64::engine::general_purpose::STANDARD
            .encode(r#"{"textures":{"SKIN":{"url":"http://textures.minecraft.net/texture/abc"}}}"#);
        assert_eq!(
            skin_url(&textures).as_deref(),
            Some("https://textures.minecraft.net/texture/abc")
        );
        let evil = base64::engine::general_purpose::STANDARD
            .encode(r#"{"textures":{"SKIN":{"url":"http://example.com/x"}}}"#);
        assert_eq!(skin_url(&evil), None);
    }

    #[test]
    fn queue_position_handles_earlier_mention_and_out_of_order_instants() {
        assert_eq!(
            queue_position("Your position in queue is below\nPosition in queue: 42"),
            Some(42)
        );
        let mut s = Session::default();
        let t = Instant::now();
        let later = t + Duration::from_secs(10);
        s.logged_in(later);
        let _ = s.phase(t);
        s.on_text_with("Position in queue: 5", t, Some(5));
    }

    #[test]
    fn oversized_icon_file_is_rejected() {
        let path = std::env::temp_dir().join(format!("pp_big_icon_{}.png", std::process::id()));
        std::fs::write(&path, vec![0u8; MAX_SKIN + 10]).unwrap();
        assert!(icon_from_file(path.to_str().unwrap()).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn apng_subframe_mismatch_is_rejected_without_panic() {
        let mut skin = vec![[0u8; 4]; 64 * 64];
        skin[0] = [255, 0, 0, 255];
        let mut bytes = Vec::new();
        let mut e = png::Encoder::new(&mut bytes, 64, 64);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.set_animated(2, 0).unwrap();
        let mut w = e.write_header().unwrap();
        w.set_frame_dimension(1, 1).unwrap();
        w.write_image_data(&[255, 0, 0, 255]).unwrap();
        w.set_frame_dimension(64, 64).unwrap();
        w.write_image_data(&skin.concat()).unwrap();
        drop(w);
        assert!(decode(&bytes).is_err());
        assert!(face_from_skin(&bytes).is_none());
    }
}
