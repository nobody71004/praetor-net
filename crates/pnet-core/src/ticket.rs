//! Game tickets: who a player is, signed by the account service.
//!
//! The account service (on leonidamp.org the master server) signs a ticket for one account and one game server. The launcher
//! fetches it when the player presses Play, the game sends it in its `Hello`, and the server checks the signature with the
//! public key of the service. So any server knows who joined: without a database, without asking anybody at that moment, and
//! without ever seeing a password or a session. A ticket names the key of the server that it is for, so it is worth nothing on
//! another one.
//!
//! This is not the join token of [`crate::join`], which a closed server checks in the handshake to keep strangers out. A ticket
//! travels inside the encrypted connection and only says who somebody is.
//!
//! ```text
//! "LMT1." + base64url( body || Ed25519 signature over "LeonidaMP game ticket 1\0" || body )
//! body: key id u8 · issued u64 · expires u64 · account u64 · server [u8; 16] · flags u8 ·
//!       username (length u8, bytes) · display name (length u8, bytes) · nonce [u8; 8]        numbers little-endian, seconds
//! ```

use std::fmt;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand_core::{OsRng, RngCore};
use sha2::{Digest, Sha256};

/// Every ticket starts with this, so that a server can tell it from a session token of an older launcher.
pub const PREFIX: &str = "LMT1.";
pub const MAX_USERNAME: usize = 32;
/// Bytes, not letters. A longer display name is cut at a letter.
pub const MAX_DISPLAY_NAME: usize = 64;
/// How long a ticket is good. The game comes back with the same one after a break, so it covers a long evening.
pub const LIFE_SECS: u64 = 24 * 60 * 60;
/// Clocks of two machines differ. A ticket is not refused over less than this.
pub const CLOCK_SLACK_SECS: u64 = 180;
pub const FINGERPRINT_LEN: usize = 16;

const SIGNED_AS: &[u8] = b"LeonidaMP game ticket 1\0";
const SIGNATURE_LEN: usize = 64;
const NONCE_LEN: usize = 8;
const SMALLEST: usize = 1 + 8 + 8 + 8 + FINGERPRINT_LEN + 1 + 1 + 1 + NONCE_LEN + SIGNATURE_LEN;
const LARGEST: usize = SMALLEST + MAX_USERNAME + MAX_DISPLAY_NAME;

/// The account has a second step at its sign-in.
pub const FLAG_TWO_STEP: u8 = 1;

/// Which server a ticket is for: the beginning of the SHA-256 of its public key (`server.pub`).
pub type Fingerprint = [u8; FINGERPRINT_LEN];

pub fn fingerprint(server_public_key: &[u8]) -> Fingerprint {
    Sha256::digest(server_public_key)[..FINGERPRINT_LEN].try_into().expect("a hash is longer")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub account_id: u64,
    pub username: String,
    pub display_name: String,
    pub issued_at: u64,
    pub expires_at: u64,
    pub server: Fingerprint,
    pub flags: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketError {
    Malformed,
    UnknownKey,
    BadSignature,
    Expired,
    NotYet,
    OtherServer,
}

impl fmt::Display for TicketError {
    /// The player reads this on a card in the game that shows 58 letters. The bridge stops trying when it reads "sign in",
    /// because another try with the same ticket cannot help.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed | Self::BadSignature => "sign in again: press Play in the launcher",
            Self::UnknownKey => "this server cannot check who you are; sign in again later",
            Self::Expired => "sign-in ran out; sign in again with Play in the launcher",
            Self::NotYet => "a clock is wrong; sign in again in a few minutes",
            Self::OtherServer => "sign in for this server: press Play on it again",
        })
    }
}

impl std::error::Error for TicketError {}

/// Whether a token in a `Hello` is a ticket. Anything else is a session token of an older launcher.
pub fn is_ticket(token: &str) -> bool {
    token.trim_start().starts_with(PREFIX)
}

fn cut(text: &str, most: usize) -> &str {
    let mut end = text.len().min(most);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn signed(body: &[u8]) -> Vec<u8> {
    [SIGNED_AS, body].concat()
}

/// Signs a ticket. `seed` is the 32-byte Ed25519 key of the account service, `key_id` its number in the list of keys.
pub fn issue(key_id: u8, seed: &[u8; 32], ticket: &Ticket) -> Result<String> {
    if ticket.account_id == 0 || ticket.username.is_empty() || ticket.username.len() > MAX_USERNAME {
        bail!("a ticket needs an account with a username of 1 to {MAX_USERNAME} bytes");
    }
    if ticket.expires_at <= ticket.issued_at {
        bail!("a ticket has to end after it begins");
    }
    let display_name = cut(&ticket.display_name, MAX_DISPLAY_NAME);
    let mut nonce = [0_u8; NONCE_LEN];
    OsRng.fill_bytes(&mut nonce);
    let mut bytes = Vec::with_capacity(LARGEST);
    bytes.push(key_id);
    bytes.extend(ticket.issued_at.to_le_bytes());
    bytes.extend(ticket.expires_at.to_le_bytes());
    bytes.extend(ticket.account_id.to_le_bytes());
    bytes.extend(ticket.server);
    bytes.push(ticket.flags);
    for text in [ticket.username.as_str(), display_name] {
        bytes.push(text.len() as u8);
        bytes.extend(text.as_bytes());
    }
    bytes.extend(nonce);
    let signature = SigningKey::from_bytes(seed).sign(&signed(&bytes)).to_bytes();
    bytes.extend(signature);
    Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

/// A new signing key: the secret seed, and the public half that servers get.
pub fn generate_key() -> ([u8; 32], [u8; 32]) {
    let key = SigningKey::generate(&mut OsRng);
    (key.to_bytes(), key.verifying_key().to_bytes())
}

pub fn public_key(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// Reads one field after the other.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], TicketError> {
        if self.0.len() < count {
            return Err(TicketError::Malformed);
        }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8, TicketError> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Result<u64, TicketError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("eight bytes")))
    }

    fn text(&mut self, most: usize) -> Result<String, TicketError> {
        let length = usize::from(self.byte()?);
        if length > most {
            return Err(TicketError::Malformed);
        }
        let text = std::str::from_utf8(self.take(length)?).map_err(|_| TicketError::Malformed)?;
        if text.chars().any(char::is_control) {
            return Err(TicketError::Malformed);
        }
        Ok(text.to_string())
    }
}

/// The public keys of an account service. There can be several: a new one is announced before the old one goes.
#[derive(Clone, Default)]
pub struct Keys(Vec<(u8, VerifyingKey)>);

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.0.iter().map(|(id, _)| id)).finish()
    }
}

impl Keys {
    pub fn new(keys: impl IntoIterator<Item = (u8, [u8; 32])>) -> Result<Self> {
        let keys = keys
            .into_iter()
            .map(|(id, bytes)| Ok((id, VerifyingKey::from_bytes(&bytes).context("not an Ed25519 public key")?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self(keys))
    }

    /// The answer of `GET /v1/account/keys`: `{"keys": [{"id": 1, "key": "<base64, 32 bytes>"}]}`.
    pub fn from_json(text: &str) -> Result<Self> {
        #[derive(serde::Deserialize)]
        struct Key {
            id: u8,
            key: String,
        }
        #[derive(serde::Deserialize)]
        struct List {
            keys: Vec<Key>,
        }
        let list: List = serde_json::from_str(text).context("not a list of account keys")?;
        if list.keys.is_empty() {
            bail!("the list of account keys is empty");
        }
        Self::new(
            list.keys
                .into_iter()
                .map(|key| {
                    let bytes = STANDARD.decode(key.key.trim()).context("account key is not base64")?;
                    let bytes: [u8; 32] = bytes.try_into().map_err(|_| anyhow::anyhow!("an account key has 32 bytes"))?;
                    Ok((key.id, bytes))
                })
                .collect::<Result<Vec<_>>>()?,
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Who the ticket is about, if it is real, still good, and for this server.
    pub fn verify(&self, token: &str, server: &Fingerprint, now: u64) -> Result<Ticket, TicketError> {
        let encoded = token.trim().strip_prefix(PREFIX).ok_or(TicketError::Malformed)?;
        if encoded.len() > LARGEST * 4 / 3 + 4 {
            return Err(TicketError::Malformed);
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| TicketError::Malformed)?;
        if bytes.len() < SMALLEST || bytes.len() > LARGEST {
            return Err(TicketError::Malformed);
        }
        let (body, signature) = bytes.split_at(bytes.len() - SIGNATURE_LEN);
        // Nothing of the body is used before the signature is right, except which key signed it.
        let signature = Signature::from_bytes(signature.try_into().expect("64 bytes"));
        let mut known = false;
        let genuine = self.0.iter().filter(|(id, _)| *id == body[0]).any(|(_, key)| {
            known = true;
            key.verify_strict(&signed(body), &signature).is_ok()
        });
        if !genuine {
            return Err(if known { TicketError::BadSignature } else { TicketError::UnknownKey });
        }
        let mut reader = Reader(&body[1..]);
        let (issued_at, expires_at, account_id) = (reader.number()?, reader.number()?, reader.number()?);
        let for_server: Fingerprint = reader.take(FINGERPRINT_LEN)?.try_into().expect("checked length");
        let flags = reader.byte()?;
        let username = reader.text(MAX_USERNAME)?;
        let display_name = reader.text(MAX_DISPLAY_NAME)?;
        reader.take(NONCE_LEN)?;
        if !reader.0.is_empty() || account_id == 0 || username.is_empty() {
            return Err(TicketError::Malformed);
        }
        if &for_server != server {
            return Err(TicketError::OtherServer);
        }
        if now > expires_at.saturating_add(CLOCK_SLACK_SECS) {
            return Err(TicketError::Expired);
        }
        if issued_at > now.saturating_add(CLOCK_SLACK_SECS) {
            return Err(TicketError::NotYet);
        }
        Ok(Ticket { account_id, username, display_name, issued_at, expires_at, server: for_server, flags })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn ticket(server: Fingerprint) -> Ticket {
        Ticket {
            account_id: 77,
            username: "palmtree".into(),
            display_name: "Palm Tree 🌴".into(),
            issued_at: NOW,
            expires_at: NOW + LIFE_SECS,
            server,
            flags: FLAG_TWO_STEP,
        }
    }

    #[test]
    fn a_ticket_says_who_somebody_is() {
        let (seed, public) = generate_key();
        assert_eq!(public_key(&seed), public);
        let here = fingerprint(b"the public key of a server");
        let keys = Keys::new([(3, public)]).unwrap();
        let text = issue(3, &seed, &ticket(here)).unwrap();
        assert!(is_ticket(&text) && !is_ticket(&"a".repeat(64)));
        assert_eq!(keys.verify(&text, &here, NOW + 5).unwrap(), ticket(here));
        // Two tickets are never the same text, and both fit into one message of the game.
        assert_ne!(text, issue(3, &seed, &ticket(here)).unwrap());
        assert!(text.len() < 400, "{}", text.len());
    }

    #[test]
    fn it_only_works_on_its_server_and_in_its_time() {
        let (seed, public) = generate_key();
        let (here, there) = (fingerprint(b"here"), fingerprint(b"there"));
        let keys = Keys::new([(1, public)]).unwrap();
        let text = issue(1, &seed, &ticket(here)).unwrap();
        assert_eq!(keys.verify(&text, &there, NOW), Err(TicketError::OtherServer));
        assert!(keys.verify(&text, &here, NOW + LIFE_SECS + CLOCK_SLACK_SECS).is_ok());
        assert_eq!(keys.verify(&text, &here, NOW + LIFE_SECS + CLOCK_SLACK_SECS + 1), Err(TicketError::Expired));
        assert!(keys.verify(&text, &here, NOW - CLOCK_SLACK_SECS).is_ok());
        assert_eq!(keys.verify(&text, &here, NOW - CLOCK_SLACK_SECS - 1), Err(TicketError::NotYet));
    }

    #[test]
    fn no_changed_or_foreign_ticket_is_accepted() {
        let (seed, public) = generate_key();
        let here = fingerprint(b"here");
        let keys = Keys::new([(1, public)]).unwrap();
        let text = issue(1, &seed, &ticket(here)).unwrap();
        let bytes = URL_SAFE_NO_PAD.decode(text.strip_prefix(PREFIX).unwrap()).unwrap();
        for at in 0..bytes.len() {
            let mut other = bytes.clone();
            other[at] ^= 1;
            let other = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(other));
            assert!(keys.verify(&other, &here, NOW).is_err(), "byte {at} can be changed");
        }
        for length in 0..bytes.len() {
            let short = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&bytes[..length]));
            assert!(keys.verify(&short, &here, NOW).is_err());
        }
        let (stranger, _) = generate_key();
        let forged = issue(1, &stranger, &ticket(here)).unwrap();
        assert_eq!(keys.verify(&forged, &here, NOW), Err(TicketError::BadSignature));
        let unknown = issue(2, &seed, &ticket(here)).unwrap();
        assert_eq!(keys.verify(&unknown, &here, NOW), Err(TicketError::UnknownKey));
        for nonsense in ["", "LMT1.", "LMT1.***", "LMT2.AAAA", &"A".repeat(5000)] {
            assert_eq!(keys.verify(nonsense, &here, NOW), Err(TicketError::Malformed));
        }
    }

    #[test]
    fn long_and_wrong_names() {
        let (seed, public) = generate_key();
        let here = fingerprint(b"here");
        let keys = Keys::new([(1, public)]).unwrap();
        let mut long = ticket(here);
        long.username = "u".repeat(MAX_USERNAME);
        long.display_name = "é🌴".repeat(20);
        let text = issue(1, &seed, &long).unwrap();
        let read = keys.verify(&text, &here, NOW).unwrap();
        assert!(read.display_name.len() <= MAX_DISPLAY_NAME && long.display_name.starts_with(&read.display_name));
        assert!(text.len() < 400);
        long.username.push('u');
        assert!(issue(1, &seed, &long).is_err());
        let mut nobody = ticket(here);
        nobody.account_id = 0;
        assert!(issue(1, &seed, &nobody).is_err());
        // A control character in a name could break a line of a log or a chat.
        let mut odd = ticket(here);
        odd.display_name = "two\nlines".into();
        let text = issue(1, &seed, &odd).unwrap();
        assert_eq!(keys.verify(&text, &here, NOW), Err(TicketError::Malformed));
    }

    #[test]
    fn every_reason_fits_on_the_card_and_ends_the_tries() {
        use TicketError::*;
        for error in [Malformed, UnknownKey, BadSignature, Expired, NotYet, OtherServer] {
            let text = error.to_string();
            assert!(text.len() <= 58 && text.contains("sign in"), "{text}");
        }
    }

    #[test]
    fn the_list_of_keys_is_read_from_json() {
        let (seed, public) = generate_key();
        let json = format!(r#"{{"keys":[{{"id":9,"key":"{}","since":5}}],"other":1}}"#, STANDARD.encode(public));
        let keys = Keys::from_json(&json).unwrap();
        let here = fingerprint(b"here");
        assert!(keys.verify(&issue(9, &seed, &ticket(here)).unwrap(), &here, NOW).is_ok());
        for wrong in ["", "{}", r#"{"keys":[]}"#, r#"{"keys":[{"id":1,"key":"AAAA"}]}"#, r#"{"keys":[{"id":300,"key":""}]}"#] {
            assert!(Keys::from_json(wrong).is_err(), "{wrong}");
        }
    }
}
