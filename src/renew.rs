//! The Minecraft sign-in (a token that lasts about a day) while the bot is
//! online and when it rejoins.
//!
//! Joining a server with a stale token makes azalea sign in again, and the
//! sign-ins of every bot on one address share a rate limit. So the token is
//! renewed in the background while the bot is online, and a rejoin that
//! can't renew it waits like the first sign-in does, not like a plain
//! reconnect.

use std::{sync::Arc, time::Duration};

use azalea::{
    account::Account,
    app::{App, Plugin, Update},
    ecs as bevy_ecs,
    ecs::prelude::*,
    login::AuthFailedEvent,
    prelude::*,
};
use parking_lot::Mutex;
use rand::RngExt;
use sha2::{Digest, Sha256};

use crate::{State, account_label, config::AuthMode, unix_now};

/// The first wait after a failed sign-in, doubled up to [`WAIT_MAX`].
pub const WAIT: Duration = Duration::from_secs(300);
pub const WAIT_MAX: Duration = Duration::from_secs(3600);
/// A token that expires within this is renewed while the bot is online.
pub const RENEW_WITHIN: Duration = Duration::from_secs(3 * 3600);
/// How often the token is looked at.
pub const CHECK_EVERY: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    /// HTTP 429: too many sign-ins from this address.
    RateLimited,
    /// Network or server trouble.
    Transient,
    /// A revoked token or an account that can't sign in: only `--login` helps.
    Permanent,
}

/// What a failed login says about the sign-in, or `None` if it isn't about
/// the sign-in (the join itself failed, say): the usual reconnect wait
/// applies.
pub fn classify(error: &str, rate_limited: bool) -> Option<Cause> {
    let refresh = error.contains("Couldn't refresh access token");
    if rate_limited || error.contains("429") {
        return Some(Cause::RateLimited);
    }
    if !refresh {
        return None;
    }
    let permanent = [
        "sign-in is needed",
        "invalid_grant",
        "don't own the game",
        "401",
        "404",
    ];
    if permanent.iter().any(|p| error.contains(p)) {
        Some(Cause::Permanent)
    } else {
        Some(Cause::Transient)
    }
}

/// Short log summary for an `AuthError` failure without raw HTTP bodies.
pub fn failure_summary(f: azalea::auth::AuthFailure) -> &'static str {
    match f {
        azalea::auth::AuthFailure::RateLimited => "HTTP 429 rate limited",
        azalea::auth::AuthFailure::Transient => "network or server error",
        azalea::auth::AuthFailure::Permanent => "sign-in rejected",
    }
}

/// The wait after a failure, given the one before it (`None` for the
/// first): [`WAIT`] doubling up to [`WAIT_MAX`]. A permanent failure waits
/// the longest.
pub fn next_wait(cause: Cause, prev: Option<Duration>) -> Duration {
    match (cause, prev) {
        (Cause::Permanent, _) => WAIT_MAX,
        (_, None) => WAIT,
        (_, Some(p)) => (p * 2).clamp(WAIT, WAIT_MAX),
    }
}

/// The log line (and webhook reason) of a rejoin that waits for the sign-in.
pub fn rejoin_text(cause: Cause, wait: Duration) -> String {
    let min = wait.as_secs().div_ceil(60);
    match cause {
        Cause::RateLimited => format!(
            "can't renew the sign-in (too many sign-ins from this address): rejoining in \
             {min} min; or sign in again with --login through another address"
        ),
        Cause::Transient => format!(
            "can't renew the sign-in (network or server trouble): rejoining in {min} min"
        ),
        Cause::Permanent => format!(
            "can't renew the sign-in (it was turned down): sign in again with --login; \
             trying again in {min} min"
        ),
    }
}

/// Whether a Minecraft token that expires at `expires_at` (unix seconds)
/// should be renewed at `now`.
pub fn renew_due(expires_at: u64, now: u64) -> bool {
    expires_at <= now.saturating_add(RENEW_WITHIN.as_secs())
}

/// Where a bot starts in the check cycle, 0 to [`CHECK_EVERY`], from a hash
/// of the account: bots of one machine don't renew together.
pub fn first_check(account: &str) -> Duration {
    let h = Sha256::digest(account.as_bytes());
    let n = u64::from_be_bytes(h[8..16].try_into().expect("8 bytes"));
    Duration::from_millis(n % CHECK_EVERY.as_millis() as u64)
}

#[derive(Default)]
struct Watch {
    /// The login that just failed, until the disconnect uses it.
    failed: Option<Cause>,
    /// The last wait of failed rejoins in a row.
    wait: Option<Duration>,
}

/// What the failed logins of this run said, shared between the ECS system
/// that sees them and the disconnect handler.
#[derive(Clone, Default)]
pub struct AuthWatch(Arc<Mutex<Watch>>);

impl AuthWatch {
    pub fn failed(&self, cause: Cause) {
        self.0.lock().failed = Some(cause);
    }

    /// The wait for the rejoin after a login that failed on the sign-in,
    /// with the text for the log; `None` if the last disconnect wasn't one.
    pub fn rejoin(&self) -> Option<(Duration, String)> {
        let mut w = self.0.lock();
        let cause = w.failed.take()?;
        let wait = next_wait(cause, w.wait);
        w.wait = Some(wait);
        Some((wait, rejoin_text(cause, wait)))
    }

    /// A failed login is waiting for its disconnect.
    pub fn pending(&self) -> bool {
        self.0.lock().failed.is_some()
    }

    /// A login worked: the waits start over.
    pub fn logged_in(&self) {
        *self.0.lock() = Watch::default();
    }
}

fn read_failures(mut failed: MessageReader<AuthFailedEvent>, watch: Res<WatchRes>) {
    for f in failed.read() {
        if let Some(cause) = classify(&f.error, f.rate_limited) {
            watch.0.failed(cause);
        }
    }
}

#[derive(Resource)]
struct WatchRes(AuthWatch);

/// Hands the failed logins to [`AuthWatch`].
pub struct AuthWatchPlugin(pub AuthWatch);

impl Plugin for AuthWatchPlugin {
    fn build(&self, app: &mut App) {
        app.insert_resource(WatchRes(self.0.clone()))
            .add_systems(Update, read_failures);
    }
}

/// While online, renews the Minecraft token before it runs out, so a later
/// rejoin doesn't need a sign-in. `refresh` changes the token the account
/// joins with, so nothing else is needed. A failure waits like a failed
/// rejoin and never disconnects.
pub fn start(bot: &Client, state: &State) {
    let (bot, state) = (bot.clone(), state.clone());
    tokio::spawn(async move {
        let cfg = state.cfg();
        if cfg.auth != AuthMode::Microsoft {
            return;
        }
        let key = cfg.account.clone();
        let cache = cfg.auth_cache.clone();
        drop(cfg);
        tokio::time::sleep(first_check(&key)).await;
        let mut wait: Option<Duration> = None;
        loop {
            let jitter = rand::rng().random_range(0..60_000);
            let mut sleep = CHECK_EVERY + Duration::from_millis(jitter);
            let online = state.inner.lock().online_since.is_some();
            let account = bot.component::<Account>().map(|a| a.clone()).ok();
            if let (true, Some(account)) = (online, account) {
                let expires = azalea::auth::cache::get_account_in_cache(&cache, &key)
                    .await
                    .map(|a| a.mca.expires_at);
                if expires.is_some_and(|e| renew_due(e, unix_now())) {
                    match account.refresh().await {
                        Ok(()) => {
                            wait = None;
                            let left = azalea::auth::cache::get_account_in_cache(&cache, &key)
                                .await
                                .map_or(0, |a| a.mca.expires_at.saturating_sub(unix_now()));
                            println!(
                                "sign-in renewed for {}, good for {}h",
                                account_label(&state.cfg()),
                                (left + 1800) / 3600
                            );
                        }
                        Err(e) => {
                            let cause = match e.failure() {
                                azalea::auth::AuthFailure::RateLimited => Cause::RateLimited,
                                azalea::auth::AuthFailure::Transient => Cause::Transient,
                                azalea::auth::AuthFailure::Permanent => Cause::Permanent,
                            };
                            let next = next_wait(cause, wait);
                            wait = Some(next);
                            sleep = sleep.max(next);
                            eprintln!(
                                "can't renew the sign-in of {} ({}): staying online, \
                                 trying again in {} min{}",
                                account_label(&state.cfg()),
                                failure_summary(e.failure()),
                                sleep.as_secs().div_ceil(60),
                                if cause == Cause::Permanent {
                                    "; sign in again with --login"
                                } else {
                                    ""
                                }
                            );
                        }
                    }
                }
            }
            tokio::time::sleep(sleep).await;
        }
    });
}
