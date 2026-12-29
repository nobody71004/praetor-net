//! Who a joining player is.
//!
//! The launcher sends a ticket of the account service with the join (`pnet_core::ticket`). This server checks it with the
//! public keys of that service, which it fetches when it starts and once an hour, and keeps in a file for a start without
//! internet. It never sees a password, never asks about a single player, and needs no database for it.
//!
//! In a cluster the gateway has the key of the server, so it checks the tickets. It tells the zone who the player is over
//! their own encrypted connection, and nothing that a player sends can look like that.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use parking_lot::RwLock;
use pnet_core::ticket::{self, Fingerprint, Keys, TicketError};
use tracing::{debug, info, warn};

use crate::auth::Identity;

/// Said while the keys are on their way: the join waits for it (`GameBackend::join_retry_ms`).
pub const KEYS_COMING: &str = "this server is still starting; sign in again in a moment";
pub const SIGN_IN: &str = "sign in to a LeonidaMP account";
const KEYS_EVERY: Duration = Duration::from_secs(3600);
const TRY_AGAIN: Duration = Duration::from_secs(60);
/// A ticket with a key that this server does not know makes it ask again, but not more often than this.
const NUDGE_EVERY: Duration = Duration::from_secs(30);
/// Between the parts of what a gateway tells a zone. No name can have it in it.
const MARK: char = '\u{1}';

#[derive(clap::Args, Clone, Debug)]
pub struct IdentityArgs {
    /// Account service whose sign-ins count here (its public keys are fetched from there). "off": players join by name only.
    #[arg(long, value_name = "URL", default_value = "https://leonidamp.org/api/account")]
    pub accounts_url: String,
    /// Only let players in who are signed in to their account.
    #[arg(long)]
    pub require_account: bool,
    /// Where the public keys of the account service are kept for a start without internet.
    #[arg(long, value_name = "FILE", default_value = "account-public-keys.json")]
    pub account_keys: PathBuf,
}

impl Default for IdentityArgs {
    fn default() -> Self {
        Self { accounts_url: "off".into(), require_account: false, account_keys: "account-public-keys.json".into() }
    }
}

impl IdentityArgs {
    /// What the server list says about signing in here.
    pub fn said(&self, database: bool) -> &'static str {
        let off = matches!(self.accounts_url.trim(), "" | "off" | "OFF");
        match (database || self.require_account, off) {
            (true, _) => "required",
            (false, true) => "none",
            (false, false) => "optional",
        }
    }
}

/// The account service as this server knows it.
pub struct Service {
    url: String,
    server: Fingerprint,
    file: PathBuf,
    keys: RwLock<Keys>,
    /// The first try to fetch the keys is over, whatever came of it.
    tried: AtomicBool,
    nudged: (Mutex<bool>, Condvar),
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|time| time.as_secs()).unwrap_or(0)
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .redirects(0)
        .build()
}

impl Service {
    /// None when the accounts are switched off. `server_key` is the public key that players know this server by.
    pub fn start(args: &IdentityArgs, server_key: &[u8]) -> Result<Option<Arc<Self>>> {
        let url = args.accounts_url.trim().trim_end_matches('/').to_string();
        if url.is_empty() || url.eq_ignore_ascii_case("off") {
            if args.require_account {
                bail!("--require-account needs --accounts-url");
            }
            info!("accounts: switched off, players join by name");
            return Ok(None);
        }
        let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|start| url.starts_with(start));
        if !url.starts_with("https://") && !local {
            bail!("--accounts-url must start with https://: whoever can change the keys on the way could be any player");
        }
        let service = Arc::new(Self {
            url,
            server: ticket::fingerprint(server_key),
            file: args.account_keys.clone(),
            keys: RwLock::default(),
            tried: AtomicBool::new(false),
            nudged: (Mutex::new(false), Condvar::new()),
        });
        match std::fs::read_to_string(&service.file).map(|text| Keys::from_json(&text)) {
            Ok(Ok(keys)) => *service.keys.write() = keys,
            Ok(Err(error)) => warn!("{}: {error:#}; it is fetched again", service.file.display()),
            Err(_) => {}
        }
        info!("accounts: sign-ins of {} count here", service.url);
        let follower = Arc::clone(&service);
        std::thread::Builder::new()
            .name("account-keys".into())
            .spawn(move || follower.follow())
            .context("a thread for the account keys")?;
        Ok(Some(service))
    }

    /// With these keys and without a thread, for tests.
    #[cfg(test)]
    pub fn with_keys(keys: Keys, server_key: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            url: "test".into(),
            server: ticket::fingerprint(server_key),
            file: PathBuf::new(),
            keys: RwLock::new(keys),
            tried: AtomicBool::new(true),
            nudged: (Mutex::new(false), Condvar::new()),
        })
    }

    fn fetch(&self) -> Result<Keys> {
        let text = agent()
            .get(&format!("{}/keys", self.url))
            .call()
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .into_string()?;
        let keys = Keys::from_json(&text)?;
        if let Err(error) = write_whole(&self.file, &text) {
            debug!("{}: {error}", self.file.display());
        }
        Ok(keys)
    }

    fn follow(&self) {
        let mut trouble = false;
        loop {
            let wait = match self.fetch() {
                Ok(keys) => {
                    if trouble || !self.tried.load(Ordering::Relaxed) {
                        info!("accounts: the keys of {} are here ({keys:?})", self.url);
                    }
                    trouble = false;
                    *self.keys.write() = keys;
                    KEYS_EVERY
                }
                Err(error) => {
                    if !trouble {
                        let left = if self.keys.read().is_empty() { "nobody can be checked" } else { "the old ones still count" };
                        warn!("accounts: the keys of {} cannot be fetched, {left}: {error:#}", self.url);
                    }
                    trouble = true;
                    TRY_AGAIN
                }
            };
            self.tried.store(true, Ordering::Relaxed);
            std::thread::sleep(NUDGE_EVERY.min(wait));
            let nudged = self.nudged.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut nudged, _) = self
                .nudged
                .1
                .wait_timeout_while(nudged, wait.saturating_sub(NUDGE_EVERY), |nudged| !*nudged)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *nudged = false;
        }
    }

    fn nudge(&self) {
        *self.nudged.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        self.nudged.1.notify_one();
    }

    /// Who the ticket is about. None: this server could not get any keys, so it knows nothing about anybody.
    pub fn check(&self, token: &str) -> Result<Option<Identity>, String> {
        let keys = self.keys.read();
        if keys.is_empty() {
            return if self.tried.load(Ordering::Relaxed) { Ok(None) } else { Err(KEYS_COMING.into()) };
        }
        match keys.verify(token, &self.server, now_secs()) {
            Ok(ticket) => Ok(Some(Identity {
                account_id: ticket.account_id,
                username: ticket.username,
                display_name: ticket.display_name,
            })),
            Err(error) => {
                if error == TicketError::UnknownKey {
                    self.nudge();
                }
                debug!("a ticket was refused: {error:?}");
                Err(error.to_string())
            }
        }
    }
}

fn write_whole(path: &Path, text: &str) -> std::io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let new = path.with_extension("json.new");
    std::fs::write(&new, text)?;
    std::fs::rename(&new, path)
}

/// Whether this can be a session token, which launchers before 0.5.0 send.
fn is_session(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// What a gateway passes on to a zone for the token of a player: who he is, or his session, or nothing.
pub fn for_zone(service: Option<&Service>, require: bool, token: &str) -> Result<String, String> {
    let token = token.trim();
    if ticket::is_ticket(token) {
        if let Some(identity) = service.map(|service| service.check(token)).transpose()?.flatten() {
            return Ok(vouch(&identity));
        }
    } else if is_session(token) {
        return Ok(token.to_string());
    }
    if require {
        return Err(SIGN_IN.into());
    }
    Ok(String::new())
}

/// An identity that a gateway has checked, for its zones.
pub fn vouch(identity: &Identity) -> String {
    format!("{MARK}{}{MARK}{}{MARK}{}", identity.account_id, identity.username, identity.display_name)
}

/// The other way round. Only for what comes from a gateway.
pub fn vouched(token: &str) -> Option<Identity> {
    let mut parts = token.strip_prefix(MARK)?.splitn(3, MARK);
    Some(Identity {
        account_id: parts.next()?.parse().ok().filter(|id| *id != 0)?,
        username: parts.next()?.to_string(),
        display_name: parts.next()?.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pnet_core::ticket::Ticket;

    const KEY: &[u8] = b"the public key of this server";

    fn signed(seed: &[u8; 32], server: &[u8]) -> String {
        let ticket = Ticket {
            account_id: 9,
            username: "palm".into(),
            display_name: "Palm Tree".into(),
            issued_at: now_secs(),
            expires_at: now_secs() + 60,
            server: ticket::fingerprint(server),
            flags: 0,
        };
        ticket::issue(1, seed, &ticket).unwrap()
    }

    #[test]
    fn a_zone_only_believes_its_gateway() {
        let (seed, public) = ticket::generate_key();
        let service = Service::with_keys(Keys::new([(1, public)]).unwrap(), KEY);
        let told = for_zone(Some(&service), true, &signed(&seed, KEY)).unwrap();
        let who = vouched(&told).unwrap();
        assert_eq!((who.account_id, who.username.as_str(), who.display_name.as_str()), (9, "palm", "Palm Tree"));

        // What a player sends can never arrive as if the gateway had checked it.
        for forged in [told.as_str(), "\u{1}1\u{1}admin\u{1}Admin", " \u{1}1\u{1}a\u{1}b", "nonsense", &"g".repeat(64)] {
            assert_eq!(for_zone(Some(&service), false, forged).unwrap(), "", "{forged:?}");
            assert_eq!(for_zone(Some(&service), true, forged), Err(SIGN_IN.to_string()));
        }
        let session = "ab".repeat(32);
        assert_eq!(for_zone(Some(&service), true, &session).unwrap(), session);
        let elsewhere = for_zone(Some(&service), false, &signed(&seed, b"another server")).unwrap_err();
        assert!(elsewhere.contains("press Play on it again"), "{elsewhere}");
        assert_eq!(for_zone(None, false, &signed(&seed, KEY)).unwrap(), "", "accounts are switched off");
        for nonsense in ["", "\u{1}", "\u{1}0\u{1}a\u{1}b", "\u{1}x\u{1}a\u{1}b", "\u{1}5\u{1}a"] {
            assert!(vouched(nonsense).is_none(), "{nonsense:?}");
        }
    }

    #[test]
    fn a_server_that_never_reached_the_service_knows_nobody() {
        let (seed, _) = ticket::generate_key();
        let service = Service::with_keys(Keys::default(), KEY);
        assert!(service.check(&signed(&seed, KEY)).unwrap().is_none());
        service.tried.store(false, Ordering::Relaxed);
        assert_eq!(service.check(&signed(&seed, KEY)).unwrap_err(), KEYS_COMING);
        assert!(KEYS_COMING.len() <= 58 && SIGN_IN.len() <= 58);
    }

    #[test]
    fn the_address_has_to_be_safe() {
        let args = |url: &str| IdentityArgs { accounts_url: url.into(), ..Default::default() };
        assert!(Service::start(&args("off"), KEY).unwrap().is_none());
        assert!(Service::start(&args("http://accounts.example/api"), KEY).is_err());
        assert!(Service::start(&IdentityArgs { require_account: true, ..args("off") }, KEY).is_err());
        let here = args("https://leonidamp.org/api/account");
        assert_eq!((args("off").said(false), args("off").said(true), here.said(false), here.said(true)), ("none", "required", "optional", "required"));
        assert_eq!(IdentityArgs { require_account: true, ..here }.said(false), "required");
    }
}
