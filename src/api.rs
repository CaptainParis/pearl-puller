//! A small HTTP/1.1 API, another way to ask for a pull (inspired by
//! ShaysBot's api_server). One request per connection, HTTP Basic auth,
//! JSON answers. Plaintext: keep it on localhost, or on a Tailscale address
//! (WireGuard encrypts it) for the `peer` login a hub uses.
//!
//! Players and peers never get coordinates: chambers are labels only.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use base64::Engine;
use parking_lot::Mutex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpListener,
    sync::{Semaphore, oneshot},
    time::timeout,
};
use uuid::Uuid;

use crate::{pull::Outcome, registry::valid_label, request::Refusal};

const MAX_HEAD: usize = 8 * 1024;
const MAX_BODY: usize = 1024;
const MAX_CONNECTIONS: usize = 16;
/// Connections at once from one address.
const MAX_PER_IP: usize = 8;

/// What a player asks for: a pull now, an armed pull (pulls on the first
/// tick they're online with their pearl there), or a standby (holds at the
/// chamber without pulling until they say `/pull`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pull,
    Arm,
    Standby,
}

/// What became of a request.
pub enum Queued {
    /// A new job: how many jobs run before (and including) it, and (for pulls)
    /// where its outcome arrives.
    New(usize, Option<oneshot::Receiver<Outcome>>),
    /// The player's armed pull or standby now runs out this many seconds
    /// from now.
    Extended(u64),
    /// `/pull` fired the player's standby: its place and outcome.
    Fired(usize, oneshot::Receiver<Outcome>),
}

/// What the API needs from the bot.
pub trait Backend: Send + Sync {
    /// A name from the tab list, for logging in by name.
    fn uuid_of(&self, name: &str) -> Option<Uuid>;
    fn status(&self, player: Uuid) -> Value;
    /// The player's own chambers: labels, no coordinates.
    fn chambers(&self, player: Uuid) -> Value;
    /// The bot's name, server and state, for a hub.
    fn info(&self) -> Value;
    /// The whole bot, for the `admin` login.
    fn admin_status(&self) -> Value;
    /// Every chamber, for the `admin` login.
    fn all_chambers(&self) -> Value;
    /// Queue a pull exactly like a whisper would, or an armed pull or
    /// standby (the player may be offline: `name` is theirs then). While
    /// the player holds an armed pull or standby that hasn't clicked,
    /// `Arm` and `Standby` extend it and `Pull` fires it.
    fn pull(
        &self,
        player: Uuid,
        name: Option<String>,
        label: Option<String>,
        kind: Kind,
    ) -> Result<Queued, Refusal>;
    /// End the player's armed pull or standby (queued, or running before
    /// its first click). False: nothing to cancel.
    fn cancel(&self, player: Uuid) -> bool;
    /// Detach the client attached to the bot. `None` if attach is off,
    /// else whether a client was attached.
    fn detach(&self) -> Option<bool>;
    /// Rejoin now, ending a stay offline that was to last (an autolog that
    /// never rejoins). False: the bot is online or joining.
    fn connect(&self) -> bool;
    /// Leave and stay offline until `connect` (or a restart). False: the
    /// bot isn't online.
    fn disconnect(&self) -> bool;
    /// Chat lines the bot saw after line number `after` (admin console).
    fn chat_log(&self, after: u64) -> Value;
    /// Say something in chat as the bot (a `/command` too). Err: why not.
    fn send_chat(&self, text: &str) -> Result<(), ChatError>;
    /// Set the base name (`off` or empty clears it): the name now in use.
    fn set_base_name(&self, text: &str) -> Result<Option<String>, BaseNameError>;
}

#[derive(Debug, PartialEq)]
pub enum ChatError {
    Offline(&'static str),
    Full(&'static str),
}

/// The admin console's text: 1 to 256 characters, no control characters.
fn chat_text(body: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(body).ok()?.trim();
    (!text.is_empty()
        && text.chars().count() <= 256
        && !text.chars().any(|c| c.is_control() || c == '§'))
    .then_some(text)
}

#[derive(Debug, PartialEq)]
pub enum BaseNameError {
    Invalid,
    Save,
}

impl BaseNameError {
    pub fn text(&self) -> &'static str {
        match self {
            Self::Invalid => "a base name is 1 to 32 letters, digits, _ or -",
            Self::Save => "couldn't save the change, nothing changed",
        }
    }
}

pub struct Auth {
    /// Player UUID -> API password.
    pub users: HashMap<Uuid, String>,
    /// Password of the `admin` login; empty turns it off.
    pub admin_password: String,
    /// Password of the `peer` login (a hub acting for players); empty
    /// turns it off.
    pub peer_password: String,
    pub whitelist: std::sync::Arc<parking_lot::RwLock<crate::station::Whitelist>>,
    pub lockout: Mutex<Lockout>,
    /// Pulls, arms, standbys and cancels per player.
    pub acts: Mutex<Acts>,
}

/// Act calls (`/pull`, `/arm`, `/standby`, `/cancel`) a player may make
/// per [`ACT_WINDOW`], whoever asks for them (themselves or a hub).
const MAX_ACTS: u32 = 12;
const ACT_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_PLAYERS: usize = 4096;

/// Fixed-window counter of act calls per player, bounded.
#[derive(Default)]
pub struct Acts {
    players: HashMap<Uuid, (Instant, u32)>,
}

impl Acts {
    pub fn allow(&mut self, player: Uuid, now: Instant) -> bool {
        if !self.players.contains_key(&player) && self.players.len() >= MAX_TRACKED_PLAYERS {
            self.players
                .retain(|_, (start, _)| now.duration_since(*start) < ACT_WINDOW);
            if self.players.len() >= MAX_TRACKED_PLAYERS {
                return false;
            }
        }
        let (start, n) = self.players.entry(player).or_insert((now, 0));
        if now.duration_since(*start) >= ACT_WINDOW {
            (*start, *n) = (now, 0);
        }
        if *n >= MAX_ACTS {
            return false;
        }
        *n += 1;
        true
    }
}

const MAX_FAILURES: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(30);
const MAX_TRACKED_IPS: usize = 1024;

/// The address a client is counted under: an IPv4 address as it is (also
/// when it comes IPv4-mapped), an IPv6 address as its /64. One IPv6 host
/// usually has a whole /64 to pick source addresses from, so counting each
/// address on its own would be no limit at all.
pub fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let network = u128::from(v6) & !u128::from(u64::MAX);
                IpAddr::V6(network.into())
            }
        },
    }
}

/// Failed logins per remote address ([`client_key`]): after
/// [`MAX_FAILURES`] in a row it gets 429 for [`LOCKOUT`] without its
/// credentials being looked at.
#[derive(Default)]
pub struct Lockout {
    ips: HashMap<IpAddr, Failures>,
}

struct Failures {
    count: u32,
    locked_until: Option<Instant>,
    last: Instant,
}

impl Failures {
    fn locked(&self, now: Instant) -> bool {
        self.locked_until.is_some_and(|until| now < until)
    }

    /// Nothing a new failure would add to: the lock is over and the last
    /// failure is old enough to start a new count.
    fn expired(&self, now: Instant) -> bool {
        !self.locked(now) && now.duration_since(self.last) >= LOCKOUT
    }
}

impl Lockout {
    pub fn locked(&self, ip: IpAddr, now: Instant) -> bool {
        self.ips.get(&client_key(ip)).is_some_and(|f| f.locked(now))
    }

    /// Make room for one more address: drop everything expired, else the
    /// oldest entry that isn't locked, and only when every entry is locked
    /// the oldest of those (so filling the table never unlocks an address
    /// while there is anything else to drop).
    fn make_room(&mut self, now: Instant) {
        self.ips.retain(|_, f| !f.expired(now));
        if self.ips.len() < MAX_TRACKED_IPS {
            return;
        }
        let oldest = self
            .ips
            .iter()
            .min_by_key(|(_, f)| (f.locked(now), f.last))
            .map(|(ip, _)| *ip);
        oldest.map(|ip| self.ips.remove(&ip));
    }

    /// A success doesn't clear the count (one valid login would otherwise
    /// let an IP guess another account's password forever); failures more
    /// than [`LOCKOUT`] apart start a new count.
    pub fn record(&mut self, ip: IpAddr, ok: bool, now: Instant) {
        if ok {
            return;
        }
        let ip = client_key(ip);
        if !self.ips.contains_key(&ip) && self.ips.len() >= MAX_TRACKED_IPS {
            self.make_room(now);
        }
        let f = self.ips.entry(ip).or_insert(Failures {
            count: 0,
            locked_until: None,
            last: now,
        });
        let stale = f.count > 0 && now.duration_since(f.last) >= LOCKOUT;
        if stale || f.locked_until.is_some_and(|until| now >= until) {
            // the lockout is over, or the last failure is old: count again
            f.count = 0;
            f.locked_until = None;
        }
        f.count += 1;
        f.last = now;
        if f.count >= MAX_FAILURES {
            f.locked_until = Some(now + LOCKOUT);
        }
    }
}

pub struct Timeouts {
    /// For reading the request.
    pub read: Duration,
    /// How long one job may take; a pull waits this per job in line.
    pub per_job: Duration,
}

/// Whether two secrets are equal, in time that tells nothing about them:
/// both are hashed to the same length first (so neither the length of the
/// password nor where a guess goes wrong shows), and the hashes compared
/// without stopping at the first difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    let (a, b) = (Sha256::digest(a), Sha256::digest(b));
    let diff = a
        .iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(diff) == 0
}

/// Who is asking: a player, the admin (the management TUI), or a peer (a
/// hub that checked the player itself and names them in the query).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Login {
    Player(Uuid),
    Admin,
    Peer,
}

/// Which logins a listener takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Listener {
    /// Players and the admin (localhost).
    Local,
    /// The peer login only (the Tailscale address).
    Peer,
}

/// The authenticated player or admin, or 401/403.
pub fn authenticate(
    header: Option<&str>,
    auth: &Auth,
    uuid_of: impl Fn(&str) -> Option<Uuid>,
) -> Result<Login, u16> {
    let encoded = header
        .and_then(|h| h.strip_prefix("Basic "))
        .ok_or(401u16)?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| 401u16)?;
    let decoded = String::from_utf8(decoded).map_err(|_| 401u16)?;
    let (user, password) = decoded.split_once(':').ok_or(401u16)?;
    if user == "admin" && !auth.admin_password.is_empty() {
        return if same(auth.admin_password.as_bytes(), password.as_bytes()) {
            Ok(Login::Admin)
        } else {
            Err(401)
        };
    }
    if user == "peer" && !auth.peer_password.is_empty() {
        return if same(auth.peer_password.as_bytes(), password.as_bytes()) {
            Ok(Login::Peer)
        } else {
            Err(401)
        };
    }
    let player: Option<Uuid> = user.parse().ok().or_else(|| uuid_of(user));
    let expected = player
        .and_then(|p| auth.users.get(&p))
        .filter(|e| !e.is_empty());
    // an unknown user costs one comparison too, like a wrong password
    let matches = same(
        expected.map_or(&[][..], |e| e.as_bytes()),
        password.as_bytes(),
    );
    let (Some(player), Some(_), true) = (player, expected, matches) else {
        return Err(401);
    };
    if !auth.whitelist.read().allows(player) {
        return Err(403);
    }
    Ok(Login::Player(player))
}

#[derive(Debug, PartialEq)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub authorization: Option<String>,
    /// It had an `Origin` or a `Sec-Fetch-*` header: a browser sent it.
    pub browser: bool,
    pub body: Vec<u8>,
}

/// Read one request, head capped at [`MAX_HEAD`] and body at [`MAX_BODY`]
/// Errors are HTTP status codes.
pub async fn read_request<R: AsyncBufRead + Unpin>(r: &mut R) -> Result<Request, u16> {
    let mut head = Vec::new();
    loop {
        let start = head.len();
        let room = (MAX_HEAD + 1 - start) as u64;
        match (&mut *r).take(room).read_until(b'\n', &mut head).await {
            Ok(0) | Err(_) => return Err(400),
            Ok(_) if head.len() > MAX_HEAD => return Err(431),
            Ok(_) => {}
        }
        let line = &head[start..];
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let head = std::str::from_utf8(&head).map_err(|_| 400u16)?;
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    if request_line.contains('\r') {
        return Err(400);
    }
    let mut start = request_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (start.next(), start.next(), start.next(), start.next())
    else {
        return Err(400);
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(400);
    }
    let (mut authorization, mut length, mut browser) = (None, None::<usize>, false);
    for line in lines.take_while(|l| !l.is_empty()) {
        if line.contains('\r') {
            return Err(400);
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        if name.is_empty() || name.bytes().any(|b| b <= b' ' || b >= 0x7f) {
            return Err(400);
        }
        let sec_fetch = name
            .as_bytes()
            .get(..10)
            .is_some_and(|start| start.eq_ignore_ascii_case(b"sec-fetch-"));
        if name.eq_ignore_ascii_case("authorization") {
            authorization = Some(value.trim_matches([' ', '\t']).to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            // two lengths (even equal ones) are how requests get smuggled
            // past a proxy that reads the other one
            if length.is_some() {
                return Err(400);
            }
            let v = value.trim_matches([' ', '\t']);
            if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
                return Err(400);
            }
            length = Some(v.parse().map_err(|_| 400u16)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(501);
        } else if name.eq_ignore_ascii_case("origin") || sec_fetch {
            browser = true;
        }
    }
    let length = length.unwrap_or(0);
    if length > MAX_BODY {
        return Err(413);
    }
    let mut body = vec![0; length];
    r.read_exact(&mut body).await.map_err(|_| 400u16)?;
    Ok(Request {
        method: method.to_owned(),
        target: target.to_owned(),
        authorization,
        browser,
        body,
    })
}

/// The value of `key` in a query string.
fn param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query
        .split('&')
        .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
}

fn valid_name(n: &str) -> bool {
    (1..=16).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Answer an authenticated or unauthenticated request: status and JSON body.
pub async fn route(
    req: &Request,
    peer: Option<IpAddr>,
    auth: &Auth,
    backend: &dyn Backend,
    t: &Timeouts,
    listener: Listener,
) -> (u16, String) {
    let now = Instant::now();
    // no web page may call this API (CSRF, DNS rebinding): browsers always
    // send one of these on a cross-site or scripted request
    if req.browser {
        return (403, String::new());
    }
    if peer.is_some_and(|ip| auth.lockout.lock().locked(ip, now)) {
        return (429, String::new());
    }
    let result = authenticate(req.authorization.as_deref(), auth, |n| backend.uuid_of(n));
    if let Some(ip) = peer {
        // 403 means the password was right
        let ok = !matches!(result, Err(401));
        auth.lockout.lock().record(ip, ok, now);
    }
    let login = match result {
        Ok(login) => login,
        // the password was right: say why
        Err(403) => return (403, failed("not_whitelisted", "not on the whitelist")),
        Err(status) => return (status, String::new()),
    };
    // the peer login works on the peer listener only, and nothing else does
    if (login == Login::Peer) != (listener == Listener::Peer) {
        return (403, String::new());
    }
    let (path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
    let method = req.method.as_str();
    let player = match login {
        Login::Player(player) => player,
        // the admin has its own routes and no player to act for
        Login::Admin => return route_admin(method, path, query, &req.body, backend),
        Login::Peer if (method, path) == ("GET", "/info") => {
            return (200, backend.info().to_string());
        }
        Login::Peer => {
            let Some(player) = param(query, "player").and_then(|p| p.parse::<Uuid>().ok()) else {
                return (400, failed("bad_request", "player=UUID"));
            };
            if !auth.whitelist.read().allows(player) {
                return (403, failed("not_whitelisted", "not on the whitelist"));
            }
            player
        }
    };
    // a peer's requests always return at once; the hub polls /status
    let peer_login = login == Login::Peer;
    let act = method == "POST" && ACTS.contains(&path);
    if act && !auth.acts.lock().allow(player, now) {
        return (429, failed("slow_down", "slow down"));
    }
    match (method, path) {
        ("GET", "/status") => (200, backend.status(player).to_string()),
        ("GET", "/chambers") => (200, backend.chambers(player).to_string()),
        ("POST", "/cancel") => match backend.cancel(player) {
            true => (200, json!({"result": "cancelled"}).to_string()),
            false => (409, failed("nothing_to_cancel", "nothing to cancel")),
        },
        ("POST", "/pull" | "/arm" | "/standby") => {
            let label = param(query, "label");
            if label.is_some_and(|l| !valid_label(l)) {
                return (400, failed("bad_label", "bad label"));
            }
            // only a peer names an offline player (a player logs in as
            // themselves)
            let name = param(query, "name").filter(|_| peer_login);
            if name.is_some_and(|n| !valid_name(n)) {
                return (400, failed("bad_name", "bad name"));
            }
            let kind = match path {
                "/arm" => Kind::Arm,
                "/standby" => Kind::Standby,
                _ => Kind::Pull,
            };
            let wait = !peer_login && kind == Kind::Pull && param(query, "wait") != Some("0");
            let label = label.map(str::to_owned);
            let name = name.map(str::to_owned);
            pull(
                backend,
                (player, name),
                label,
                kind,
                wait.then_some(t.per_job),
            )
            .await
        }
        ("POST", "/detach") if !peer_login => detach(backend),
        (_, "/status" | "/chambers" | "/detach") => (405, String::new()),
        (_, path) if ACTS.contains(&path) => (405, String::new()),
        _ => (404, String::new()),
    }
}

/// The calls that act for a player (and count against [`MAX_ACTS`]).
const ACTS: [&str; 4] = ["/pull", "/arm", "/standby", "/cancel"];

/// The `admin` login's routes: the whole bot's status and chambers, the
/// chat console and the detach. It has no pearls, so nothing that acts for
/// a player.
fn route_admin(
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    backend: &dyn Backend,
) -> (u16, String) {
    match (method, path) {
        ("GET", "/status") => (200, backend.admin_status().to_string()),
        ("GET", "/chambers") => (200, backend.all_chambers().to_string()),
        ("GET", "/chat") => {
            let after = param(query, "after")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            (200, backend.chat_log(after).to_string())
        }
        ("POST", "/chat") => {
            let Some(text) = chat_text(body) else {
                return (400, failed("bad_text", "1 to 256 characters, one line"));
            };
            match backend.send_chat(text) {
                Ok(()) => (200, json!({"result": "sent"}).to_string()),
                Err(ChatError::Full(why)) => (409, failed("chat_full", why)),
                Err(ChatError::Offline(why)) => (409, failed("bot_offline", why)),
            }
        }
        ("POST", "/base_name") => {
            let text = std::str::from_utf8(body).unwrap_or("\u{0}");
            match backend.set_base_name(text) {
                Ok(name) => (200, json!({"result": "set", "base_name": name}).to_string()),
                Err(e @ BaseNameError::Invalid) => (400, failed("bad_base_name", e.text())),
                Err(e @ BaseNameError::Save) => (500, failed("save_failed", e.text())),
            }
        }
        ("POST", "/detach") => detach(backend),
        ("POST", "/connect") if backend.connect() => {
            (200, json!({"result": "connecting"}).to_string())
        }
        ("POST", "/connect") => (
            409,
            failed("already_online", "the bot is online or joining"),
        ),
        ("POST", "/disconnect") if backend.disconnect() => {
            (200, json!({"result": "disconnecting"}).to_string())
        }
        ("POST", "/disconnect") => (409, failed("offline", "the bot isn't online")),
        ("POST", path) if ACTS.contains(&path) => {
            (403, failed("admin_cannot_pull", "the admin can't pull"))
        }
        (
            _,
            "/status" | "/chambers" | "/chat" | "/detach" | "/base_name" | "/connect"
            | "/disconnect",
        ) => (405, String::new()),
        (_, path) if ACTS.contains(&path) => (405, String::new()),
        _ => (404, String::new()),
    }
}

/// `POST /detach`, for a player or the admin.
fn detach(backend: &dyn Backend) -> (u16, String) {
    match backend.detach() {
        Some(true) => (200, json!({"result": "detached"}).to_string()),
        Some(false) => (409, failed("not_attached", "nobody is attached")),
        None => (404, failed("attach_off", "attach is off")),
    }
}

/// A failure's body: `reason` is a stable key, `message` says it in words.
fn failed(reason: &str, message: &str) -> String {
    json!({"result": "failed", "reason": reason, "message": message}).to_string()
}

/// Queue a pull, arm or standby, or extend or fire the player's hold. With
/// `wait` (pulls only), answer with its outcome; without, answer 202 at once
/// (the state is in `GET /status`).
async fn pull(
    backend: &dyn Backend,
    (player, name): (Uuid, Option<String>),
    label: Option<String>,
    kind: Kind,
    wait: Option<Duration>,
) -> (u16, String) {
    let (jobs, outcome) = match backend.pull(player, name, label, kind) {
        Ok(Queued::New(jobs, outcome)) => (jobs, outcome),
        Ok(Queued::Fired(jobs, outcome)) => (jobs, Some(outcome)),
        Ok(Queued::Extended(expires_in)) => {
            let body = json!({"result": "extended", "expires_in": expires_in});
            return (202, body.to_string());
        }
        Err(refusal) => {
            let body = failed(refusal.key(), &refusal.to_string());
            return (refusal.status(), body);
        }
    };
    let (Some(per_job), Some(outcome)) = (wait, outcome) else {
        let result = match kind {
            Kind::Arm => "armed",
            Kind::Standby => "standby",
            Kind::Pull => "queued",
        };
        return (202, json!({"result": result, "place": jobs}).to_string());
    };
    let jobs = u32::try_from(jobs).unwrap_or(u32::MAX);
    match timeout(per_job.saturating_mul(jobs), outcome).await {
        Ok(Ok(Outcome::Pulled)) => (200, json!({"result": "pulled"}).to_string()),
        // the result, not the request, failed: 409 like a refused one
        Ok(Ok(done @ Outcome::Failed(reason))) => (409, failed(reason.key(), done.text())),
        Ok(Err(_)) => (500, failed("job_dropped", "the job was dropped")),
        Err(_) => (504, failed("timeout", "timed out waiting for the job")),
    }
}

/// Serve one connection: one request, one answer, then close.
pub async fn connection<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    peer: Option<IpAddr>,
    auth: &Auth,
    backend: &dyn Backend,
    t: &Timeouts,
    listener: Listener,
) -> std::io::Result<()> {
    let (r, mut w) = tokio::io::split(stream);
    let mut r = tokio::io::BufReader::with_capacity(2048, r);
    let (status, body) = match timeout(t.read, read_request(&mut r)).await {
        Err(_) => (408, String::new()),
        Ok(Err(status)) => (status, String::new()),
        Ok(Ok(req)) => route(&req, peer, auth, backend, t, listener).await,
    };
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    };
    // an error always has a JSON body, like the ones the routes build
    let body = if body.is_empty() && status >= 400 {
        let key = reason.to_ascii_lowercase().replace(' ', "_");
        failed(if key.is_empty() { "error" } else { &key }, reason)
    } else {
        body
    };
    let challenge = if status == 401 {
        "WWW-Authenticate: Basic realm=\"pearl_puller\"\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n{challenge}\r\n",
        body.len()
    );
    // a client that asks and then never reads must not keep its place
    // (one of MAX_CONNECTIONS) for good
    let answer = async {
        w.write_all(head.as_bytes()).await?;
        w.write_all(body.as_bytes()).await?;
        w.shutdown().await
    };
    match timeout(t.read, answer).await {
        Ok(written) => written,
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    }
}

/// Open connections per remote address.
#[derive(Default)]
struct PerIp(Mutex<HashMap<IpAddr, usize>>);

/// One open connection from an address; dropping it frees the place.
struct IpSlot(Arc<PerIp>, IpAddr);

impl PerIp {
    fn take(self: &Arc<Self>, ip: IpAddr) -> Option<IpSlot> {
        let ip = client_key(ip);
        let mut m = self.0.lock();
        let n = m.entry(ip).or_insert(0);
        if *n >= MAX_PER_IP {
            return None;
        }
        *n += 1;
        Some(IpSlot(self.clone(), ip))
    }
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        let mut m = (self.0).0.lock();
        if let Some(n) = m.get_mut(&self.1) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.1);
            }
        }
    }
}

/// What to do about an error from `accept()`.
#[derive(Debug, PartialEq, Eq)]
enum AcceptError {
    /// One connection went wrong (the client hung up before we took it):
    /// take the next.
    Skip,
    /// The process or the system is out of file descriptors: wait for some
    /// to be closed, then go on with the same listener.
    Wait,
    /// The listener itself is broken: give it up.
    Fatal,
}

/// How long to wait when no file descriptor is free.
const ACCEPT_WAIT: Duration = Duration::from_millis(250);

fn accept_error(e: &std::io::Error) -> AcceptError {
    use std::io::ErrorKind;
    // EMFILE and ENFILE have no stable `ErrorKind`; the numbers are the
    // same on Linux, macOS and the BSDs
    const ENFILE: i32 = 23;
    const EMFILE: i32 = 24;
    match (e.kind(), e.raw_os_error()) {
        (ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::Interrupted, _) => {
            AcceptError::Skip
        }
        (_, Some(EMFILE | ENFILE)) if cfg!(unix) => AcceptError::Wait,
        _ => AcceptError::Fatal,
    }
}

/// Accept connections forever, at most [`MAX_CONNECTIONS`] at a time and
/// [`MAX_PER_IP`] from one address (extra ones are closed straight away).
/// Only an error that means the listener is broken ends it.
pub async fn serve(
    bind: &str,
    auth: Arc<Auth>,
    backend: Arc<dyn Backend>,
    t: Arc<Timeouts>,
    kind: Listener,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(bind).await?;
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let per_ip = Arc::new(PerIp::default());
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => match accept_error(&e) {
                AcceptError::Skip => continue,
                AcceptError::Wait => {
                    tokio::time::sleep(ACCEPT_WAIT).await;
                    continue;
                }
                AcceptError::Fatal => return Err(e),
            },
        };
        let Some(ip_slot) = per_ip.take(peer.ip()) else {
            continue;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (auth, backend, t) = (auth.clone(), backend.clone(), t.clone());
        tokio::spawn(async move {
            let _slots = (slot, ip_slot);
            let _ = connection(stream, Some(peer.ip()), &auth, &*backend, &t, kind).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, net::Ipv4Addr};

    use super::*;
    use crate::{pull::Reason, request::Deny};

    const ALICE: Uuid = Uuid::from_u128(1);
    const BOB: Uuid = Uuid::from_u128(2);

    /// Answers pulls with `next` (or leaves them pending) and records labels.
    #[derive(Default)]
    struct Fake {
        /// `None`: attach off; else whether a client is attached.
        attached: Mutex<Option<bool>>,
        next: Mutex<Option<Result<Outcome, Refusal>>>,
        labels: Mutex<Vec<Option<String>>>,
        /// (player, name, kind) of each pull.
        asked: Mutex<Vec<(Uuid, Option<String>, Kind)>>,
        /// Players holding an armed pull or standby: `/arm` and `/standby`
        /// extend it, `/pull` fires it, `/cancel` ends it.
        holds: Mutex<HashSet<Uuid>>,
        pending: Mutex<Vec<oneshot::Sender<Outcome>>>,
        said: Mutex<Vec<String>>,
        /// Whether the bot is online (`Default` is offline).
        online: Mutex<bool>,
    }

    impl Backend for Fake {
        fn uuid_of(&self, name: &str) -> Option<Uuid> {
            (name == "alice").then_some(ALICE)
        }
        fn status(&self, player: Uuid) -> Value {
            json!({"player": player})
        }
        fn chambers(&self, player: Uuid) -> Value {
            json!([{"owner": player}])
        }
        fn admin_status(&self) -> Value {
            json!({"admin": true})
        }
        fn all_chambers(&self) -> Value {
            json!([{"owner": "everyone"}])
        }
        fn info(&self) -> Value {
            json!({"bot": "puller"})
        }
        fn pull(
            &self,
            player: Uuid,
            name: Option<String>,
            label: Option<String>,
            kind: Kind,
        ) -> Result<Queued, Refusal> {
            self.labels.lock().push(label);
            self.asked.lock().push((player, name, kind));
            let held = self.holds.lock().contains(&player);
            if held && kind != Kind::Pull {
                return Ok(Queued::Extended(120));
            }
            let (tx, rx) = oneshot::channel();
            match self.next.lock().take() {
                Some(Err(refusal)) => return Err(refusal),
                Some(Ok(outcome)) => tx.send(outcome).unwrap(),
                None => self.pending.lock().push(tx),
            }
            if held {
                return Ok(Queued::Fired(1, rx));
            }
            if kind != Kind::Pull {
                self.holds.lock().insert(player);
            }
            Ok(Queued::New(1, (kind == Kind::Pull).then_some(rx)))
        }
        fn cancel(&self, player: Uuid) -> bool {
            self.holds.lock().remove(&player)
        }
        fn detach(&self) -> Option<bool> {
            let mut a = self.attached.lock();
            let was = *a;
            if was.is_some() {
                *a = Some(false);
            }
            was
        }
        fn connect(&self) -> bool {
            let mut on = self.online.lock();
            let was = *on;
            *on = true;
            !was
        }
        fn disconnect(&self) -> bool {
            std::mem::replace(&mut *self.online.lock(), false)
        }
        fn chat_log(&self, after: u64) -> Value {
            json!({"after": after})
        }
        fn send_chat(&self, text: &str) -> Result<(), ChatError> {
            self.said.lock().push(text.to_owned());
            Ok(())
        }
        fn set_base_name(&self, text: &str) -> Result<Option<String>, BaseNameError> {
            crate::station::parse_name(text).map_err(|()| BaseNameError::Invalid)
        }
    }

    fn auth() -> Auth {
        Auth {
            users: HashMap::from([(ALICE, "pw".to_owned()), (BOB, "bobpw".to_owned())]),
            admin_password: "adminpw".to_owned(),
            peer_password: "peerpw-0123456789".to_owned(),
            whitelist: std::sync::Arc::new(parking_lot::RwLock::new(crate::station::Whitelist {
                on: true,
                players: HashSet::from([ALICE]),
            })),
            lockout: Mutex::default(),
            acts: Mutex::default(),
        }
    }

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    fn basic(user: &str, password: &str) -> String {
        format!("Basic {}", b64(&format!("{user}:{password}")))
    }

    /// Send raw bytes over an in-memory stream (no sockets); returns the
    /// status and body.
    async fn exchange(raw: &[u8], backend: &Fake) -> (u16, String) {
        exchange_from(raw, None, &auth(), backend).await
    }

    async fn exchange_from(
        raw: &[u8],
        peer: Option<IpAddr>,
        auth: &Auth,
        backend: &Fake,
    ) -> (u16, String) {
        exchange_on(raw, peer, auth, backend, Listener::Local).await
    }

    async fn exchange_on(
        raw: &[u8],
        peer: Option<IpAddr>,
        auth: &Auth,
        backend: &Fake,
        listener: Listener,
    ) -> (u16, String) {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let t = Timeouts {
            read: Duration::from_millis(100),
            per_job: Duration::from_millis(100),
        };
        let talk = async {
            client.write_all(raw).await.unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            response
        };
        let (served, response) =
            tokio::join!(connection(server, peer, auth, backend, &t, listener), talk);
        served.unwrap();
        let status = response[9..12].parse().unwrap();
        let body = response.split_once("\r\n\r\n").unwrap().1.to_owned();
        (status, body)
    }

    async fn call(method: &str, target: &str, auth: Option<String>, b: &Fake) -> (u16, String) {
        let auth = auth
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        let raw = format!("{method} {target} HTTP/1.1\r\nHost: x\r\n{auth}\r\n");
        exchange(raw.as_bytes(), b).await
    }

    fn ip(n: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))
    }

    #[test]
    fn lockout_after_five_failures() {
        let mut l = Lockout::default();
        let t0 = Instant::now();
        for i in 0..4 {
            l.record(ip(1), false, t0);
            assert!(!l.locked(ip(1), t0), "locked after {} failures", i + 1);
        }
        l.record(ip(1), false, t0);
        assert!(l.locked(ip(1), t0));
        assert!(l.locked(ip(1), t0 + Duration::from_secs(29)));
        assert!(!l.locked(ip(2), t0), "other IPs are unaffected");
        assert!(!l.locked(ip(1), t0 + LOCKOUT));
        // once the lock is over a single failure doesn't lock again
        l.record(ip(1), false, t0 + LOCKOUT);
        assert!(!l.locked(ip(1), t0 + LOCKOUT));
    }

    #[test]
    fn a_success_doesnt_reset_but_time_does() {
        let mut l = Lockout::default();
        let t0 = Instant::now();
        for _ in 0..4 {
            l.record(ip(1), false, t0);
        }
        // a valid login (another account) between guesses changes nothing
        l.record(ip(1), true, t0);
        assert!(!l.locked(ip(1), t0));
        l.record(ip(1), false, t0);
        assert!(l.locked(ip(1), t0));
        // failures far apart start over
        let mut l = Lockout::default();
        for i in 0..10 {
            l.record(ip(1), false, t0 + LOCKOUT * (i + 1));
        }
        assert!(!l.locked(ip(1), t0 + LOCKOUT * 10));
    }

    #[test]
    fn a_full_lockout_table_keeps_the_locked_addresses() {
        let mut l = Lockout::default();
        let t0 = Instant::now();
        let addr = |i: usize| IpAddr::V4(Ipv4Addr::from(i as u32 + 1));
        // the first IP is locked and the oldest entry
        for _ in 0..MAX_FAILURES {
            l.record(addr(0), false, t0);
        }
        for i in 1..MAX_TRACKED_IPS {
            l.record(addr(i), false, t0 + Duration::from_millis(i as u64));
        }
        assert_eq!(l.ips.len(), MAX_TRACKED_IPS);
        assert!(l.locked(addr(0), t0));
        let later = t0 + Duration::from_secs(1);
        l.record(addr(MAX_TRACKED_IPS), false, later);
        assert_eq!(l.ips.len(), MAX_TRACKED_IPS);
        // flooding the table doesn't unlock anyone: the oldest entry that
        // isn't locked goes
        assert!(l.locked(addr(0), later), "the locked entry stays");
        assert!(!l.ips.contains_key(&addr(1)), "oldest unlocked evicted");
        assert!(l.ips.contains_key(&addr(2)));
        assert!(l.ips.contains_key(&addr(MAX_TRACKED_IPS)));
        // once entries are old, they all go before anything else does
        let much_later = later + LOCKOUT * 2;
        l.record(addr(MAX_TRACKED_IPS + 1), false, much_later);
        assert_eq!(l.ips.len(), 1);
        // every entry locked: the oldest of them makes room
        let mut l = Lockout::default();
        for i in 0..MAX_TRACKED_IPS {
            for _ in 0..MAX_FAILURES {
                l.record(addr(i), false, t0 + Duration::from_millis(i as u64));
            }
        }
        l.record(addr(MAX_TRACKED_IPS), false, later);
        assert_eq!(l.ips.len(), MAX_TRACKED_IPS);
        assert!(!l.ips.contains_key(&addr(0)));
        assert!(l.locked(addr(1), later));
    }

    #[test]
    fn ipv6_addresses_count_as_their_64() {
        let v6 = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(client_key(ip(7)), ip(7));
        assert_eq!(client_key(v6("::ffff:10.0.0.7")), ip(7), "IPv4-mapped");
        assert_eq!(
            client_key(v6("2001:db8:1:2:aaaa:bbbb:cccc:dddd")),
            v6("2001:db8:1:2::")
        );
        // guesses spread over one /64 are one client
        let mut l = Lockout::default();
        let t0 = Instant::now();
        for host in 1..=MAX_FAILURES {
            l.record(v6(&format!("2001:db8:1:2::{host:x}")), false, t0);
        }
        assert!(l.locked(v6("2001:db8:1:2::ffff"), t0));
        assert!(!l.locked(v6("2001:db8:1:3::1"), t0), "another /64");
        assert_eq!(l.ips.len(), 1);
        // and so are its connections
        let per_ip = Arc::new(PerIp::default());
        let held: Vec<_> = (0..MAX_PER_IP)
            .map(|i| per_ip.take(v6(&format!("2001:db8::{i:x}"))).unwrap())
            .collect();
        assert!(per_ip.take(v6("2001:db8::ffff")).is_none());
        assert!(per_ip.take(v6("2001:db8:0:1::1")).is_some());
        drop(held);
        assert!(per_ip.0.lock().is_empty(), "the places are given back");
    }

    #[test]
    fn accept_errors_end_the_listener_only_when_it_is_broken() {
        use std::io::{Error, ErrorKind};
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::Interrupted,
        ] {
            assert_eq!(accept_error(&Error::from(kind)), AcceptError::Skip);
        }
        #[cfg(unix)]
        for errno in [23, 24] {
            let e = Error::from_raw_os_error(errno);
            assert_eq!(accept_error(&e), AcceptError::Wait, "errno {errno}");
        }
        assert_eq!(
            accept_error(&Error::from(ErrorKind::InvalidInput)),
            AcceptError::Fatal
        );
    }

    #[tokio::test]
    async fn locked_ip_gets_429_even_with_the_right_password() {
        let (a, b) = (auth(), Fake::default());
        let send = |user: &str, password: &str, peer: IpAddr| {
            let raw = format!(
                "GET /status HTTP/1.1\r\nAuthorization: {}\r\n\r\n",
                basic(user, password)
            );
            let (a, b) = (&a, &b);
            async move { exchange_from(raw.as_bytes(), Some(peer), a, b).await.0 }
        };
        for _ in 0..MAX_FAILURES {
            assert_eq!(send("alice", "wrong", ip(1)).await, 401);
        }
        assert_eq!(send("alice", "pw", ip(1)).await, 429);
        // locked before credentials are parsed
        let garbage = b"GET /status HTTP/1.1\r\nAuthorization: Basic !!\r\n\r\n";
        assert_eq!(exchange_from(garbage, Some(ip(1)), &a, &b).await.0, 429);
        assert_eq!(send("alice", "pw", ip(2)).await, 200);
        // a success doesn't reset the count
        for _ in 0..4 {
            assert_eq!(send("alice", "wrong", ip(3)).await, 401);
        }
        assert_eq!(send("alice", "pw", ip(3)).await, 200);
        assert_eq!(send("admin", "wrong", ip(3)).await, 401);
        assert_eq!(send("alice", "pw", ip(3)).await, 429);
    }

    #[test]
    fn authentication() {
        let a = auth();
        let by_name = |n: &str| (n == "alice").then_some(ALICE);
        let check = |h: &str| authenticate(Some(h), &a, by_name);
        assert_eq!(authenticate(None, &a, by_name), Err(401));
        assert_eq!(check("Bearer abc"), Err(401));
        assert_eq!(check("Basic !!notbase64"), Err(401));
        assert_eq!(check(&format!("Basic {}", b64("nocolon"))), Err(401));
        assert_eq!(check(&basic("alice", "wrong")), Err(401));
        assert_eq!(check(&basic("alice", "pw!")), Err(401));
        assert_eq!(check(&basic("carol", "pw")), Err(401));
        assert_eq!(check(&basic("alice", "pw")), Ok(Login::Player(ALICE)));
        assert_eq!(
            check(&basic(&ALICE.to_string(), "pw")),
            Ok(Login::Player(ALICE))
        );
        // right password, not whitelisted
        assert_eq!(check(&basic(&BOB.to_string(), "bobpw")), Err(403));
        // the admin login, and no admin without a password
        assert_eq!(check(&basic("admin", "adminpw")), Ok(Login::Admin));
        assert_eq!(check(&basic("admin", "pw")), Err(401));
        let off = Auth {
            admin_password: String::new(),
            ..auth()
        };
        assert_eq!(
            authenticate(Some(&basic("admin", "")), &off, by_name),
            Err(401)
        );
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"abc", b"ab"));
        assert!(same(b"", b"") && !same(b"", b"a"));
        // a user with no password on file never matches an empty one
        assert_eq!(check(&basic("carol", "")), Err(401));
        assert_eq!(check(&basic(&Uuid::from_u128(9).to_string(), "")), Err(401));
    }

    #[tokio::test]
    async fn parses_a_request() {
        let raw = b"POST /pull?label=x HTTP/1.1\r\nauthorization: Basic Zm9v\r\nContent-Length: 2\r\n\r\nhi";
        let req = read_request(&mut &raw[..]).await.unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/pull?label=x");
        assert_eq!(req.authorization.as_deref(), Some("Basic Zm9v"));
    }

    #[tokio::test]
    async fn limits_and_malformed_requests() {
        let big_head = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        assert_eq!(read_request(&mut big_head.as_bytes()).await, Err(431));
        let big_body = format!(
            "POST /pull HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        assert_eq!(read_request(&mut big_body.as_bytes()).await, Err(413));
        let chunked = "POST /pull HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(read_request(&mut chunked.as_bytes()).await, Err(501));
        for bad in [
            "GARBAGE\r\n\r\n",
            "GET / SPDY/3\r\n\r\n",
            "GET / HTTP/1.1\r\nno colon\r\n\r\n",
            "GET / HTTP/1.1\r\n",
        ] {
            assert_eq!(read_request(&mut bad.as_bytes()).await, Err(400), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_second_content_length_is_refused() {
        for bad in [
            "POST /chat HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nhi",
            "POST /chat HTTP/1.1\r\nContent-Length: 2\r\ncontent-length: 0\r\n\r\nhi",
            "POST /chat HTTP/1.1\r\nContent-Length: 0\r\nCONTENT-LENGTH: 2\r\n\r\nhi",
        ] {
            assert_eq!(read_request(&mut bad.as_bytes()).await, Err(400), "{bad:?}");
        }
        let one = "POST /chat HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi";
        let req = read_request(&mut one.as_bytes()).await.unwrap();
        assert_eq!(req.body, b"hi");
        // through the whole connection: 400 with a JSON body, nothing said
        let b = Fake::default();
        let raw = format!(
            "POST /chat HTTP/1.1\r\nAuthorization: {}\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\nhi",
            basic("admin", "adminpw")
        );
        assert_eq!(
            exchange(raw.as_bytes(), &b).await,
            (400, failed("bad_request", "Bad Request"))
        );
        assert!(b.said.lock().is_empty());
    }

    /// A client that sends a request and never reads the answer is given up
    /// on after the timeout, so it can't hold a connection slot for good.
    #[tokio::test]
    async fn a_client_that_never_reads_times_out() {
        // room for the request, but not for the answer
        let (mut client, server) = tokio::io::duplex(64);
        let t = Timeouts {
            read: Duration::from_millis(100),
            per_job: Duration::from_millis(100),
        };
        let (a, b) = (auth(), Fake::default());
        client
            .write_all(b"GET /nope HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let started = Instant::now();
        let served = connection(server, None, &a, &b, &t, Listener::Local).await;
        assert_eq!(
            served.unwrap_err().kind(),
            std::io::ErrorKind::TimedOut,
            "not a hang"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(client);
    }

    #[tokio::test]
    async fn slow_clients_time_out() {
        // the request never ends: 408 after the read timeout, not a hang
        let (status, _) = exchange(b"GET /status HTTP/1.1\r\n", &Fake::default()).await;
        assert_eq!(status, 408);
    }

    #[tokio::test]
    async fn routes_need_auth_first() {
        let b = Fake::default();
        let denied = call("GET", "/status", None, &b).await;
        assert_eq!(
            denied,
            (401, failed("unauthorized", "Unauthorized")),
            "JSON, not empty"
        );
        assert_eq!(call("GET", "/nope", None, &b).await.0, 401);
        let bob = Some(basic(&BOB.to_string(), "bobpw"));
        assert_eq!(call("GET", "/status", bob, &b).await.0, 403);
        let alice = || Some(basic("alice", "pw"));
        assert_eq!(call("GET", "/nope", alice(), &b).await.0, 404);
        assert_eq!(call("GET", "/pull", alice(), &b).await.0, 405);
        let status = call("GET", "/status", alice(), &b).await;
        assert_eq!(status, (200, json!({"player": ALICE}).to_string()));
        let chambers = call("GET", "/chambers", alice(), &b).await;
        assert_eq!(chambers, (200, json!([{"owner": ALICE}]).to_string()));
    }

    #[tokio::test]
    async fn admin_sees_everything_but_never_pulls() {
        let b = Fake::default();
        let admin = || Some(basic("admin", "adminpw"));
        let status = call("GET", "/status", admin(), &b).await;
        assert_eq!(status, (200, json!({"admin": true}).to_string()));
        let chambers = call("GET", "/chambers", admin(), &b).await;
        assert_eq!(chambers, (200, json!([{"owner": "everyone"}]).to_string()));
        assert_eq!(call("POST", "/pull", admin(), &b).await.0, 403);
        assert!(b.labels.lock().is_empty());
        assert_eq!(call("POST", "/detach", admin(), &b).await.0, 404);
        assert_eq!(call("GET", "/nope", admin(), &b).await.0, 404);
    }

    /// The admin's routes are its own: nothing falls through to a player's
    /// route with a made-up player, and the act limit isn't touched.
    #[tokio::test]
    async fn admin_routes_are_explicit() {
        let (a, b) = (auth(), Fake::default());
        let admin = || Some(basic("admin", "adminpw"));
        *b.attached.lock() = Some(true);
        assert_eq!(
            call("POST", "/detach", admin(), &b).await,
            (200, r#"{"result":"detached"}"#.to_owned())
        );
        for (method, path) in [
            ("POST", "/status"),
            ("DELETE", "/chambers"),
            ("PUT", "/chat"),
            ("GET", "/detach"),
            ("GET", "/pull"),
            ("GET", "/cancel"),
        ] {
            let status = call(method, path, admin(), &b).await.0;
            assert_eq!(status, 405, "{method} {path}");
        }
        for path in ["/pull", "/arm", "/standby", "/cancel"] {
            let raw = format!(
                "POST {path} HTTP/1.1\r\nAuthorization: {}\r\n\r\n",
                admin().unwrap()
            );
            for _ in 0..MAX_ACTS + 2 {
                let (status, body) = exchange_from(raw.as_bytes(), None, &a, &b).await;
                assert_eq!(status, 403, "{path}");
                assert!(body.contains("admin_cannot_pull"), "{body}");
            }
        }
        assert!(b.asked.lock().is_empty());
        assert!(a.acts.lock().players.is_empty(), "no nil player counted");
    }

    #[tokio::test]
    async fn pull_results() {
        let b = Fake::default();
        let alice = || Some(basic("alice", "pw"));
        *b.next.lock() = Some(Ok(Outcome::Pulled));
        let pulled = call("POST", "/pull?label=base", alice(), &b).await;
        assert_eq!(pulled, (200, r#"{"result":"pulled"}"#.to_owned()));
        assert_eq!(b.labels.lock().last(), Some(&Some("base".to_owned())));

        *b.next.lock() = Some(Ok(Outcome::Failed(Reason::OwnerLeft)));
        let left = call("POST", "/pull", alice(), &b).await;
        assert_eq!(left, (409, failed("owner_left", "you left")));
        assert_eq!(b.labels.lock().last(), Some(&None));

        *b.next.lock() = Some(Err(Refusal::Denied(Deny::QueueFull)));
        assert_eq!(call("POST", "/pull", alice(), &b).await.0, 503);

        // a job that never reports back: 504 after the job deadline
        assert_eq!(call("POST", "/pull", alice(), &b).await.0, 504);
        // a bad label never reaches the queue
        let before = b.labels.lock().len();
        assert_eq!(call("POST", "/pull?label=a%20b", alice(), &b).await.0, 400);
        assert_eq!(b.labels.lock().len(), before);

        // attached: pulls are refused as busy
        *b.next.lock() = Some(Err(Refusal::Busy));
        assert_eq!(
            call("POST", "/pull", alice(), &b).await,
            (503, failed("busy", "busy"))
        );
        // a job cut short by an attach
        *b.next.lock() = Some(Ok(Outcome::Failed(Reason::Attached)));
        assert_eq!(
            call("POST", "/pull", alice(), &b).await,
            (409, failed("attached", "bot is being controlled"))
        );
    }

    #[tokio::test]
    async fn detach_needs_auth_and_reports() {
        let b = Fake::default();
        let alice = || Some(basic("alice", "pw"));
        assert_eq!(call("POST", "/detach", None, &b).await.0, 401);
        let bob = Some(basic(&BOB.to_string(), "bobpw"));
        assert_eq!(
            call("POST", "/detach", bob, &b).await.0,
            403,
            "not on the whitelist"
        );
        assert_eq!(
            call("POST", "/detach", alice(), &b).await,
            (404, failed("attach_off", "attach is off"))
        );
        *b.attached.lock() = Some(true);
        assert_eq!(call("GET", "/detach", alice(), &b).await.0, 405);
        assert_eq!(
            call("POST", "/detach", alice(), &b).await,
            (200, r#"{"result":"detached"}"#.to_owned())
        );
        assert_eq!(
            call("POST", "/detach", alice(), &b).await,
            (409, failed("not_attached", "nobody is attached"))
        );
    }

    #[tokio::test]
    async fn admin_console_reads_and_says() {
        let b = Fake::default();
        let admin = basic("admin", "adminpw");
        assert_eq!(
            call("GET", "/chat?after=7", Some(admin.clone()), &b).await,
            (200, r#"{"after":7}"#.to_owned())
        );
        let post = |body: &str| {
            format!(
                "POST /chat HTTP/1.1\r\nAuthorization: {admin}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        assert_eq!(
            exchange(post("/msg Alice hi").as_bytes(), &b).await,
            (200, r#"{"result":"sent"}"#.to_owned())
        );
        assert_eq!(exchange(post("  ").as_bytes(), &b).await.0, 400);
        assert_eq!(exchange(post("a\nb").as_bytes(), &b).await.0, 400);
        assert_eq!(*b.said.lock(), ["/msg Alice hi"]);
        // players have no console
        assert_eq!(
            call("GET", "/chat", Some(basic("alice", "pw")), &b).await.0,
            404
        );
    }

    #[tokio::test]
    async fn the_admin_connects_and_disconnects_the_bot() {
        let b = Fake::default();
        let admin = || Some(basic("admin", "adminpw"));
        assert_eq!(
            call("POST", "/disconnect", admin(), &b).await,
            (409, failed("offline", "the bot isn't online"))
        );
        assert_eq!(
            call("POST", "/connect", admin(), &b).await,
            (200, r#"{"result":"connecting"}"#.to_owned())
        );
        assert_eq!(
            call("POST", "/connect", admin(), &b).await,
            (
                409,
                failed("already_online", "the bot is online or joining")
            )
        );
        assert_eq!(
            call("POST", "/disconnect", admin(), &b).await,
            (200, r#"{"result":"disconnecting"}"#.to_owned())
        );
        assert_eq!(call("GET", "/connect", admin(), &b).await.0, 405);
        assert_eq!(call("GET", "/disconnect", admin(), &b).await.0, 405);
        // players and the peer can't
        assert_eq!(call("POST", "/connect", None, &b).await.0, 401);
        for path in ["/connect", "/disconnect"] {
            assert_eq!(
                call("POST", path, Some(basic("alice", "pw")), &b).await.0,
                404
            );
        }
        assert!(!*b.online.lock(), "nothing of theirs ran");
    }

    async fn call_peer(
        method: &str,
        target: &str,
        auth: Option<String>,
        b: &Fake,
    ) -> (u16, String) {
        let auth = auth
            .map(|a| format!("Authorization: {a}\r\n"))
            .unwrap_or_default();
        let raw = format!("{method} {target} HTTP/1.1\r\nHost: x\r\n{auth}\r\n");
        exchange_on(
            raw.as_bytes(),
            None,
            &super::tests::auth(),
            b,
            Listener::Peer,
        )
        .await
    }

    #[tokio::test]
    async fn the_peer_login_works_on_the_peer_listener_only() {
        let b = Fake::default();
        let peer = Some(basic("peer", "peerpw-0123456789"));
        // not on the local listener
        let (status, _) = call("GET", "/info", peer.clone(), &b).await;
        assert_eq!(status, 403);
        // and players and the admin not on the peer listener
        let (status, _) = call_peer("GET", "/status", Some(basic("alice", "pw")), &b).await;
        assert_eq!(status, 403);
        let (status, _) = call_peer("GET", "/status", Some(basic("admin", "adminpw")), &b).await;
        assert_eq!(status, 403);
        let (status, _) = call_peer("GET", "/info", Some(basic("peer", "nope")), &b).await;
        assert_eq!(status, 401);
        let (status, body) = call_peer("GET", "/info", peer, &b).await;
        assert_eq!((status, body.as_str()), (200, r#"{"bot":"puller"}"#));
    }

    #[tokio::test]
    async fn a_peer_acts_for_a_whitelisted_player_and_never_waits() {
        let b = Fake::default();
        let peer = || Some(basic("peer", "peerpw-0123456789"));
        let (status, _) = call_peer("GET", "/status", peer(), &b).await;
        assert_eq!(status, 400, "no player");
        let target = format!("/status?player={BOB}");
        let (status, _) = call_peer("GET", &target, peer(), &b).await;
        assert_eq!(status, 403, "bob isn't whitelisted");
        let target = format!("/status?player={ALICE}");
        let (status, body) = call_peer("GET", &target, peer(), &b).await;
        assert_eq!(status, 200);
        assert!(body.contains(&ALICE.to_string()));
        // an arm for an offline player, by name; pending forever, answered at
        // once
        let target = format!("/arm?player={ALICE}&name=alice_1&label=base");
        let (status, body) = call_peer("POST", &target, peer(), &b).await;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"place":1,"result":"armed"}"#)
        );
        let target = format!("/pull?player={ALICE}");
        let (status, body) = call_peer("POST", &target, peer(), &b).await;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"place":1,"result":"queued"}"#)
        );
        assert_eq!(
            *b.asked.lock(),
            [
                (ALICE, Some("alice_1".to_owned()), Kind::Arm),
                (ALICE, None, Kind::Pull)
            ]
        );
        let target = format!("/arm?player={ALICE}&name=bad%20name");
        let (status, _) = call_peer("POST", &target, peer(), &b).await;
        assert_eq!(status, 400);
        let target = format!("/detach?player={ALICE}");
        let (status, _) = call_peer("POST", &target, peer(), &b).await;
        assert_eq!(status, 405);
    }

    #[tokio::test]
    async fn a_player_arms_and_pulls_without_waiting() {
        let b = Fake::default();
        // a player can't name someone else
        let (status, body) = call("POST", "/arm?name=bob", Some(basic("alice", "pw")), &b).await;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"place":1,"result":"armed"}"#)
        );
        let (status, _) = call("POST", "/pull?wait=0", Some(basic("alice", "pw")), &b).await;
        assert_eq!(status, 202);
        assert_eq!(
            *b.asked.lock(),
            [(ALICE, None, Kind::Arm), (ALICE, None, Kind::Pull)]
        );
        let (status, _) = call("POST", "/arm", Some(basic("admin", "adminpw")), &b).await;
        assert_eq!(status, 403);
    }

    #[tokio::test]
    async fn standby_extend_fire_and_cancel() {
        let b = Fake::default();
        let alice = || Some(basic("alice", "pw"));
        let (status, body) = call("POST", "/standby?label=base", alice(), &b).await;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"place":1,"result":"standby"}"#)
        );
        // a second standby or arm extends it
        for again in ["/standby", "/arm"] {
            let (status, body) = call("POST", again, alice(), &b).await;
            assert_eq!(
                (status, body.as_str()),
                (202, r#"{"expires_in":120,"result":"extended"}"#)
            );
        }
        // /pull fires it, with the usual pull reply
        *b.next.lock() = Some(Ok(Outcome::Pulled));
        let (status, body) = call("POST", "/pull", alice(), &b).await;
        assert_eq!((status, body.as_str()), (200, r#"{"result":"pulled"}"#));
        let (status, body) = call("POST", "/pull?wait=0", alice(), &b).await;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"place":1,"result":"queued"}"#)
        );
        let kinds: Vec<Kind> = b.asked.lock().iter().map(|a| a.2).collect();
        assert_eq!(
            kinds,
            [
                Kind::Standby,
                Kind::Standby,
                Kind::Arm,
                Kind::Pull,
                Kind::Pull
            ]
        );
        // cancel once, then nothing is left
        let (status, body) = call("POST", "/cancel", alice(), &b).await;
        assert_eq!((status, body.as_str()), (200, r#"{"result":"cancelled"}"#));
        let (status, body) = call("POST", "/cancel", alice(), &b).await;
        assert_eq!(
            (status, body),
            (409, failed("nothing_to_cancel", "nothing to cancel"))
        );
        assert_eq!(call("GET", "/cancel", alice(), &b).await.0, 405);
        assert_eq!(call("GET", "/standby", alice(), &b).await.0, 405);
        // bad labels never reach the bot
        assert_eq!(
            call("POST", "/standby?label=a%20b", alice(), &b).await.0,
            400
        );
        // refusals from the hold limits
        *b.next.lock() = Some(Err(Refusal::Denied(Deny::TooSoon)));
        let (status, body) = call("POST", "/standby", alice(), &b).await;
        assert_eq!((status, body), (429, failed("too_soon", "too soon")));
        *b.next.lock() = Some(Err(Refusal::Denied(Deny::HoldLimit)));
        let (status, body) = call("POST", "/arm", alice(), &b).await;
        assert_eq!((status, body), (409, failed("hold_limit", "hold limit")));
        // the admin has nothing to hold or cancel
        let admin = || Some(basic("admin", "adminpw"));
        assert_eq!(call("POST", "/standby", admin(), &b).await.0, 403);
        assert_eq!(call("POST", "/cancel", admin(), &b).await.0, 403);
    }

    #[tokio::test]
    async fn a_peer_standbys_and_cancels_for_a_player() {
        let b = Fake::default();
        let peer = || Some(basic("peer", "peerpw-0123456789"));
        let target = format!("/standby?player={ALICE}&name=alice_1");
        let (status, body) = call_peer("POST", &target, peer(), &b).await;
        assert_eq!(
            (status, body.as_str()),
            (202, r#"{"place":1,"result":"standby"}"#)
        );
        let (status, _) = call_peer("POST", "/cancel", peer(), &b).await;
        assert_eq!(status, 400, "no player");
        let target = format!("/cancel?player={ALICE}");
        let (status, body) = call_peer("POST", &target, peer(), &b).await;
        assert_eq!((status, body.as_str()), (200, r#"{"result":"cancelled"}"#));
    }

    #[tokio::test]
    async fn browsers_are_refused_before_anything_else() {
        let b = Fake::default();
        let auth = basic("alice", "pw");
        for header in [
            "Origin: http://evil.example",
            "origin: null",
            "Sec-Fetch-Site: cross-site",
            "sec-fetch-mode: no-cors",
        ] {
            let raw = format!("POST /pull HTTP/1.1\r\nAuthorization: {auth}\r\n{header}\r\n\r\n");
            assert_eq!(
                exchange(raw.as_bytes(), &b).await,
                (403, failed("forbidden", "Forbidden")),
                "{header}"
            );
        }
        assert!(b.asked.lock().is_empty());
        // and they don't count as failed logins
        let a = super::tests::auth();
        for _ in 0..MAX_FAILURES + 2 {
            let raw = format!(
                "GET /status HTTP/1.1\r\nOrigin: x\r\nAuthorization: {}\r\n\r\n",
                basic("alice", "no")
            );
            assert_eq!(
                exchange_from(raw.as_bytes(), Some(ip(9)), &a, &b).await.0,
                403
            );
        }
        assert!(!a.lockout.lock().locked(ip(9), Instant::now()));
    }

    #[tokio::test]
    async fn every_answer_has_the_safe_headers() {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let t = Timeouts {
            read: Duration::from_millis(100),
            per_job: Duration::from_millis(100),
        };
        let (a, b) = (auth(), Fake::default());
        let talk = async {
            client
                .write_all(b"GET /nope HTTP/1.1\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            response
        };
        let (_, response) =
            tokio::join!(connection(server, None, &a, &b, &t, Listener::Local), talk);
        for h in [
            "Content-Type: application/json\r\n",
            "Cache-Control: no-store\r\n",
            "X-Content-Type-Options: nosniff\r\n",
        ] {
            assert!(response.contains(h), "{h:?} in {response:?}");
        }
    }

    #[tokio::test]
    async fn act_calls_are_limited_per_player() {
        let b = Fake::default();
        let alice = || Some(basic("alice", "pw"));
        let a = auth();
        let mut statuses = Vec::new();
        for _ in 0..MAX_ACTS + 1 {
            *b.next.lock() = Some(Ok(Outcome::Pulled));
            let raw = format!(
                "POST /pull HTTP/1.1\r\nAuthorization: {}\r\n\r\n",
                alice().unwrap()
            );
            statuses.push(exchange_from(raw.as_bytes(), None, &a, &b).await);
        }
        assert!(statuses[..MAX_ACTS as usize].iter().all(|s| s.0 == 200));
        assert_eq!(
            statuses.last().unwrap(),
            &(429, failed("slow_down", "slow down"))
        );
        // reads aren't acts
        let raw = format!(
            "GET /status HTTP/1.1\r\nAuthorization: {}\r\n\r\n",
            alice().unwrap()
        );
        assert_eq!(exchange_from(raw.as_bytes(), None, &a, &b).await.0, 200);
        let mut acts = Acts::default();
        let t0 = Instant::now();
        assert!((0..MAX_ACTS).all(|_| acts.allow(ALICE, t0)));
        assert!(!acts.allow(ALICE, t0));
        assert!(acts.allow(BOB, t0));
        assert!(acts.allow(ALICE, t0 + ACT_WINDOW));
    }

    #[test]
    fn connections_per_ip_are_capped() {
        let per_ip = Arc::new(PerIp::default());
        let held: Vec<_> = (0..MAX_PER_IP)
            .map(|_| per_ip.take(ip(1)).unwrap())
            .collect();
        assert!(per_ip.take(ip(1)).is_none());
        assert!(per_ip.take(ip(2)).is_some());
        drop(held);
        assert!(per_ip.take(ip(1)).is_some());
        assert!(per_ip.0.lock().get(&ip(1)).is_none_or(|n| *n <= 1));
    }

    #[tokio::test]
    async fn base_name_route_validates_and_clears() {
        let (a, b) = (auth(), Fake::default());
        let admin = || basic("admin", "adminpw");
        let post = |body: &[u8]| {
            let mut raw = format!(
                "POST /base_name HTTP/1.1\r\nAuthorization: {}\r\nContent-Length: {}\r\n\r\n",
                admin(),
                body.len()
            )
            .into_bytes();
            raw.extend_from_slice(body);
            raw
        };
        let (code, body) = exchange_from(&post(b"hogwarts"), None, &a, &b).await;
        assert_eq!(code, 200);
        assert!(body.contains("\"base_name\":\"hogwarts\""), "{body}");
        let (code, body) = exchange_from(&post(b"off"), None, &a, &b).await;
        assert_eq!(code, 200);
        assert!(body.contains("\"base_name\":null"), "{body}");
        let (code, body) = exchange_from(&post(b""), None, &a, &b).await;
        assert_eq!(code, 200);
        assert!(body.contains("\"base_name\":null"), "{body}");
        let (code, body) = exchange_from(&post(b"bad name"), None, &a, &b).await;
        assert_eq!(code, 400);
        assert!(body.contains("bad_base_name"), "{body}");
        let (code, _) = exchange_from(&post(&[0xff]), None, &a, &b).await;
        assert_eq!(code, 400);
        let get = format!("GET /base_name HTTP/1.1\r\nAuthorization: {}\r\n\r\n", admin());
        assert_eq!(exchange_from(get.as_bytes(), None, &a, &b).await.0, 405);
        let alice = format!("POST /base_name HTTP/1.1\r\nAuthorization: {}\r\n\r\n", basic("alice", "pw"));
        assert_eq!(exchange_from(alice.as_bytes(), None, &a, &b).await.0, 404);
    }

    #[tokio::test]
    async fn read_request_rejects_smuggling_forms() {
        for raw in [
            b"GET / HTTP/1.1\r\nContent-Length : 0\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\n: val\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nContent-Length: +2\r\n\r\nhi".as_slice(),
            b"GET / HTTP/1.1\r\nX-A: 1\rOrigin: http://evil\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhi".as_slice(),
            b"GET / HTTP/1.999\r\n\r\n".as_slice(),
            b"GET / HTTP/1.1\r\nX-Bad: \xff\r\n\r\n".as_slice(),
        ] {
            let mut r = tokio::io::BufReader::new(raw);
            assert_eq!(read_request(&mut r).await, Err(400), "{:?}", String::from_utf8_lossy(raw));
        }
        let mut mixed = tokio::io::BufReader::new(b"GET / HTTP/1.0\nHost: a\n\r\n".as_slice());
        assert_eq!(read_request(&mut mixed).await.unwrap().method, "GET");
    }

    #[test]
    fn empty_password_in_users_is_rejected() {
        let mut a = auth();
        a.users.insert(ALICE, String::new());
        let h = basic(&ALICE.to_string(), "");
        assert_eq!(authenticate(Some(&h), &a, |_| None), Err(401));
    }

    #[test]
    fn acts_table_prunes_and_caps() {
        let mut acts = Acts::default();
        let t0 = Instant::now();
        for i in 0..MAX_TRACKED_PLAYERS {
            assert!(acts.allow(Uuid::from_u128(i as u128), t0));
        }
        assert!(!acts.allow(Uuid::from_u128(99_999), t0));
        assert!(acts.allow(Uuid::from_u128(99_999), t0 + ACT_WINDOW));
    }

    #[test]
    fn chat_text_handles_utf8_and_controls() {
        assert!(chat_text(&"😀".repeat(256).into_bytes()).is_some());
        assert!(chat_text(&"😀".repeat(257).into_bytes()).is_none());
        assert!(chat_text(b"hi\0").is_none());
        assert!(chat_text(b"hi\x7f").is_none());
        assert!(chat_text("hi§a".as_bytes()).is_none());
    }
}
