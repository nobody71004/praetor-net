//! PRAETOR NET/1 key exchange and session key schedule.
//!
//! The shape follows PRAETOR-HS/1 (hybrid X-Wing KEM, HKDF-SHA256, explicit
//! confirmation) but fits one datagram per flight:
//!
//! ```text
//! C -> S  PNET init:   magic(4) ver(1) type(1) rsv(2) nonceC(16)
//!                      ephC X25519 pk(32) X-Wing ct(1120) nameLen(1)
//!                      name(n) tokenLen(2) joinToken(t) cookieLen(1)
//!                      cookie(c)
//! S -> C  PNET challenge: magic(4) ver(1) type(5) rsv(2) cookie(16)
//!                      slot(8)
//! S -> C  PNET accept: magic(4) ver(1) type(1) rsv(2) conn(4) nonceS(16)
//!                      ephS X25519 pk(32) confirmS(32)
//! C -> S  PNET confirm: magic(4) ver(1) type(1) rsv(2) confirmC(32)
//! S -> C  PNET reject:  magic(4) ver(1) type(4) reason(1) rsv(2)
//! ```
//!
//! The cookie is stateless: `HMAC(cookie_secret, address || port || time slot)`.
//! The server sends a challenge before it allocates a pending slot, so a
//! spoofed source address cannot occupy handshake state. A real client reads
//! the cookie and sends its init again with the cookie appended.
//!
//! `ss1` is the X-Wing secret (ML-KEM-768 to the pinned server key plus
//! X25519 against its static key), exactly the construction in
//! `praetor::xwing`. `ssE` is an ephemeral X25519 secret between the two
//! one-time keys, so a later compromise of the server key cannot recover a
//! recorded session.
//!
//! This is a new datagram profile. It is not PSEAL/1 and does not claim the
//! audited PSEAL envelope. Per-packet records use ChaCha20-Poly1305 with a
//! sequence-derived nonce (see `packet.rs`).

use std::fs;
use std::path::Path;

use anyhow::{anyhow, bail, Result};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use praetor::util::{ct_eq, sha256, sha3_256};
use praetor::xwing;
use rand_core::OsRng;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::join::{self, TokenError};

pub const SERVER_PK_LEN: usize = xwing::XWING_PK_BYTES; // 1216
pub const SERVER_SK_LEN: usize = xwing::XWING_SK_BYTES; // 2432
pub const XWING_CT_LEN: usize = xwing::XWING_CT_BYTES; // 1120

pub const HS_MAGIC: [u8; 4] = *b"PNET";
pub const HS_VERSION: u8 = 3;
pub const HS_INIT: u8 = 1;
pub const HS_ACCEPT: u8 = 2;
pub const HS_CONFIRM: u8 = 3;
pub const HS_REJECT: u8 = 4;
pub const HS_CHALLENGE: u8 = 5;
pub const COOKIE_LEN: usize = 16;
pub const COOKIE_SLOT_SECS: u64 = 10;
pub const HS_CHALLENGE_FIXED: usize = 4 + 1 + 1 + 2 + COOKIE_LEN + 8;

/// magic + version + type + reserved + nonce + eph pk + KEM ct
pub const HS_INIT_FIXED: usize = 4 + 1 + 1 + 2 + 16 + 32 + XWING_CT_LEN; // 1176
/// magic + version + type + reserved + conn + nonce + eph pk + confirm
pub const HS_ACCEPT_FIXED: usize = 4 + 1 + 1 + 2 + 4 + 16 + 32 + 32; // 92
pub const HS_CONFIRM_FIXED: usize = 4 + 1 + 1 + 2 + 32; // 40
/// magic + version + type + reason + reserved
pub const HS_REJECT_FIXED: usize = 8; // 8
pub const HS_INIT_META_LEN: usize = 1 + 2;
pub const MAX_NAME: usize = 32;
pub const MAX_INIT_LEN: usize =
    HS_INIT_FIXED + HS_INIT_META_LEN + MAX_NAME + join::TOKEN_MAX_LEN + 1 + COOKIE_LEN;

pub const REJECT_BAD_TOKEN: u8 = 1;
pub const REJECT_EXPIRED_TOKEN: u8 = 2;
pub const REJECT_NAME_MISMATCH: u8 = 3;

pub struct InitMeta<'a> {
    pub name: &'a str,
    pub token: &'a [u8],
    /// Empty on the first init. A stateless challenge fills it.
    pub cookie: &'a [u8],
}

/// Truncated HMAC over the source address, port and time slot.
fn cookie_mac(secret: &[u8; 32], addr: std::net::SocketAddr, slot: u64) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(secret).expect("HMAC accepts any key");
    mac.update(b"PRAETOR/1/cookie");
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            mac.update(&[4]);
            mac.update(&ip.octets());
        }
        std::net::IpAddr::V6(ip) => {
            mac.update(&[6]);
            mac.update(&ip.octets());
        }
    }
    mac.update(&addr.port().to_le_bytes());
    mac.update(&slot.to_le_bytes());
    mac.finalize().into_bytes().into()
}

pub fn cookie_for(
    secret: &[u8; 32],
    addr: std::net::SocketAddr,
    now_unix: u64,
) -> [u8; COOKIE_LEN] {
    let mac = cookie_mac(secret, addr, now_unix / COOKIE_SLOT_SECS);
    mac[..COOKIE_LEN].try_into().expect("length is fixed")
}

/// Accept the current and previous slot, so a cookie that crosses a slot
/// boundary between challenge and init still works.
pub fn verify_cookie(
    secret: &[u8; 32],
    cookie: &[u8],
    addr: std::net::SocketAddr,
    now_unix: u64,
) -> bool {
    if cookie.len() != COOKIE_LEN {
        return false;
    }
    let slot = now_unix / COOKIE_SLOT_SECS;
    let current = cookie_for(secret, addr, now_unix);
    if ct_eq(cookie, &current) {
        return true;
    }
    let previous = cookie_mac(secret, addr, slot.wrapping_sub(1));
    ct_eq(cookie, &previous[..COOKIE_LEN])
}

/// Stateless challenge. It carries no server state, so a spoofed init only
/// causes one HMAC and one send to the claimed source.
pub fn cookie_challenge(
    secret: &[u8; 32],
    addr: std::net::SocketAddr,
    now_unix: u64,
) -> [u8; HS_CHALLENGE_FIXED] {
    let mut out = [0u8; HS_CHALLENGE_FIXED];
    out[..4].copy_from_slice(&HS_MAGIC);
    out[4] = HS_VERSION;
    out[5] = HS_CHALLENGE;
    out[8..8 + COOKIE_LEN].copy_from_slice(&cookie_for(secret, addr, now_unix));
    out[8 + COOKIE_LEN..].copy_from_slice(&(now_unix / COOKIE_SLOT_SECS).to_le_bytes());
    out
}

pub fn parse_cookie_challenge(data: &[u8]) -> Option<[u8; COOKIE_LEN]> {
    if data.len() != HS_CHALLENGE_FIXED
        || &data[..4] != HS_MAGIC.as_slice()
        || data[4] != HS_VERSION
        || data[5] != HS_CHALLENGE
    {
        return None;
    }
    data[8..8 + COOKIE_LEN].try_into().ok()
}

const LABEL_SS: &[u8] = b"PRAETOR-NET/1";
const LABEL_SESSION: &[u8] = b"PRAETOR/1/session";
const LABEL_CONFIRM_S: &[u8] = b"PRAETOR/1/server-confirm";
const LABEL_CONFIRM_C: &[u8] = b"PRAETOR/1/client-confirm";

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Copy)]
pub struct SessionKeys {
    pub c2s: [u8; 32],
    pub s2c: [u8; 32],
}

impl std::fmt::Debug for SessionKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionKeys([redacted])")
    }
}

pub struct ClientHandshake {
    init: Vec<u8>,
    base_len: usize,
    eph_secret: [u8; 32],
    ss1: [u8; 32],
    nonce_c: [u8; 16],
}

impl ClientHandshake {
    pub fn init(&self) -> &[u8] {
        &self.init
    }

    /// Append the cookie from a stateless challenge. The KEM ciphertext and
    /// nonce stay the same; only the trailing cookie field changes.
    pub fn set_cookie(&mut self, cookie: [u8; COOKIE_LEN]) {
        // Drop the empty trailing cookie field, then write the real one.
        self.init.truncate(self.base_len - 1);
        self.init.push(COOKIE_LEN as u8);
        self.init.extend_from_slice(&cookie);
    }
}

pub struct ServerHandshake {
    accept: Vec<u8>,
    confirm_key: [u8; 32],
    transcript_hash: [u8; 32],
    keys: SessionKeys,
    pub name: String,
}

impl ServerHandshake {
    pub fn accept(&self) -> &[u8] {
        &self.accept
    }

    pub fn keys(&self) -> SessionKeys {
        self.keys
    }

    pub fn verify_confirm(&self, message: &[u8]) -> bool {
        if message.len() != HS_CONFIRM_FIXED || &message[..8] != confirm_header().as_slice() {
            return false;
        }
        let expected = hmac_sha256(&self.confirm_key, &[LABEL_CONFIRM_C, &self.transcript_hash]);
        ct_eq(&message[8..], &expected)
    }
}

fn confirm_header() -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&HS_MAGIC);
    out[4] = HS_VERSION;
    out[5] = HS_CONFIRM;
    out
}

fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// Generate a persistent server identity. Write the public half for clients.
pub fn keygen(out_dir: &Path) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let (pk, sk) = xwing::keygen();
    if pk.len() != SERVER_PK_LEN || sk.len() != SERVER_SK_LEN {
        bail!("praetor xwing returned an unexpected key size");
    }
    fs::create_dir_all(out_dir)?;
    let public = out_dir.join("server.pub");
    let secret = out_dir.join("server.key");
    fs::write(&public, &pk)?;
    fs::write(&secret, &sk)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;
    }
    let _ = join_keygen(out_dir)?;
    Ok((public, secret))
}

/// Generate only the join-token key pair. This does not rotate `server.key`.
pub fn join_keygen(out_dir: &Path) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    fs::create_dir_all(out_dir)?;
    let (seed, public) = join::generate_keypair()?;
    let secret = out_dir.join("join.key");
    let public_path = out_dir.join("join.pub");
    fs::write(&secret, seed)?;
    fs::write(&public_path, public)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600))?;
    }
    Ok((public_path, secret))
}

pub fn load_public(path: &Path) -> Result<Vec<u8>> {
    let pk = fs::read(path)?;
    if pk.len() != SERVER_PK_LEN {
        bail!(
            "server public key must be {SERVER_PK_LEN} bytes, got {}",
            pk.len()
        );
    }
    Ok(pk)
}

pub fn load_secret(path: &Path) -> Result<Vec<u8>> {
    let sk = fs::read(path)?;
    if sk.len() != SERVER_SK_LEN {
        bail!(
            "server secret key must be {SERVER_SK_LEN} bytes, got {}",
            sk.len()
        );
    }
    Ok(sk)
}

/// The public key that belongs to a secret one. An X-Wing secret is an ML-KEM-768 key, which has its public half inside, and
/// an X25519 key.
pub fn public_of(server_sk: &[u8]) -> Result<Vec<u8>> {
    const KEM_SECRET: usize = 2400;
    const KEM_PUBLIC_AT: usize = 1152;
    const KEM_PUBLIC: usize = 1184;
    if server_sk.len() != SERVER_SK_LEN {
        bail!("server secret key must be {SERVER_SK_LEN} bytes, got {}", server_sk.len());
    }
    let curve: [u8; 32] = server_sk[KEM_SECRET..].try_into().expect("checked length");
    let mut public = server_sk[KEM_PUBLIC_AT..KEM_PUBLIC_AT + KEM_PUBLIC].to_vec();
    public.extend(x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(curve)).as_bytes());
    Ok(public)
}

pub fn load_join_public(path: &Path) -> Result<[u8; join::JOIN_PK_LEN]> {
    let pk = fs::read(path)?;
    if pk.len() != join::JOIN_PK_LEN {
        bail!(
            "join public key must be {} bytes, got {}",
            join::JOIN_PK_LEN,
            pk.len()
        );
    }
    Ok(pk.try_into().expect("length checked above"))
}

pub fn load_join_secret(path: &Path) -> Result<[u8; join::JOIN_SK_LEN]> {
    let sk = fs::read(path)?;
    if sk.len() != join::JOIN_SK_LEN {
        bail!(
            "join secret key must be {} bytes, got {}",
            join::JOIN_SK_LEN,
            sk.len()
        );
    }
    Ok(sk.try_into().expect("length checked above"))
}

fn random<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    getrandom::getrandom(&mut out).expect("operating system RNG unavailable");
    out
}

pub fn client_init(server_pk: &[u8], name: &str) -> Result<ClientHandshake> {
    client_init_with_token(server_pk, name, None)
}

pub fn client_init_with_token(
    server_pk: &[u8],
    name: &str,
    token: Option<&str>,
) -> Result<ClientHandshake> {
    if server_pk.len() != SERVER_PK_LEN {
        bail!("bad pinned server public key");
    }
    let name = sanitize_name(name);
    let token = match token {
        Some(token) => join::decode(token)?,
        None => Vec::new(),
    };
    if token.len() > join::TOKEN_MAX_LEN {
        bail!("join token is too large");
    }
    let (ct1, ss1) = xwing::encapsulate(server_pk)?;
    if ct1.len() != XWING_CT_LEN {
        bail!("bad KEM ciphertext");
    }
    let eph_secret = StaticSecret::random_from_rng(OsRng);
    let eph_pk = PublicKey::from(&eph_secret);
    let nonce_c: [u8; 16] = random();

    let mut init = Vec::with_capacity(HS_INIT_FIXED + HS_INIT_META_LEN + name.len() + token.len());
    init.extend_from_slice(&HS_MAGIC);
    init.push(HS_VERSION);
    init.push(HS_INIT);
    init.extend_from_slice(&0u16.to_le_bytes());
    init.extend_from_slice(&nonce_c);
    init.extend_from_slice(eph_pk.as_bytes());
    init.extend_from_slice(&ct1);
    init.push(name.len() as u8);
    init.extend_from_slice(name.as_bytes());
    init.extend_from_slice(&(token.len() as u16).to_le_bytes());
    init.extend_from_slice(&token);
    // The first init has no cookie. A challenge replaces this empty field.
    init.push(0);
    if init.len() != HS_INIT_FIXED + HS_INIT_META_LEN + name.len() + token.len() + 1 {
        bail!("handshake init length mismatch");
    }
    let base_len = init.len();
    Ok(ClientHandshake {
        init,
        base_len,
        eph_secret: eph_secret.to_bytes(),
        ss1,
        nonce_c,
    })
}

/// Server side of flight 1. This is the expensive ML-KEM step and is meant to
/// run on the handshake worker pool, not the packet loop.
pub fn server_accept(server_sk: &[u8], init: &[u8], conn: u32) -> Result<ServerHandshake> {
    let meta = init_meta(init)?;
    let name = meta.name.to_string();
    let nonce_c = &init[8..24];
    let eph_c = &init[24..56];
    let ct1 = &init[56..56 + XWING_CT_LEN];

    let ss1 = xwing::decapsulate(ct1, server_sk)?;

    let eph_secret = StaticSecret::random_from_rng(OsRng);
    let eph_s = PublicKey::from(&eph_secret);
    let mut client_arr = [0u8; 32];
    client_arr.copy_from_slice(eph_c);
    let client_pk = PublicKey::from(client_arr);
    let ss_e = eph_secret.diffie_hellman(&client_pk);
    if ss_e.as_bytes() == &[0u8; 32] {
        bail!("all-zero X25519 secret");
    }
    let nonce_s: [u8; 16] = random();

    let mut accept = Vec::with_capacity(HS_ACCEPT_FIXED);
    accept.extend_from_slice(&HS_MAGIC);
    accept.push(HS_VERSION);
    accept.push(HS_ACCEPT);
    accept.extend_from_slice(&0u16.to_le_bytes());
    accept.extend_from_slice(&conn.to_le_bytes());
    accept.extend_from_slice(&nonce_s);
    accept.extend_from_slice(eph_s.as_bytes());

    let transcript_hash = sha256(&[init, &accept]);
    let ss = sha3_256(&[LABEL_SS, &ss1, ss_e.as_bytes(), &transcript_hash]);
    let salt = sha256(&[nonce_c, &nonce_s]);
    let mut okm = [0u8; 96];
    Hkdf::<Sha256>::new(Some(&salt), &ss)
        .expand(LABEL_SESSION, &mut okm)
        .map_err(|_| anyhow!("HKDF length"))?;
    let mut keys = SessionKeys {
        c2s: [0u8; 32],
        s2c: [0u8; 32],
    };
    keys.c2s.copy_from_slice(&okm[..32]);
    keys.s2c.copy_from_slice(&okm[32..64]);
    let mut confirm_key = [0u8; 32];
    confirm_key.copy_from_slice(&okm[64..96]);

    let confirm_s = hmac_sha256(&confirm_key, &[LABEL_CONFIRM_S, &transcript_hash]);
    accept.extend_from_slice(&confirm_s);

    Ok(ServerHandshake {
        accept,
        confirm_key,
        transcript_hash,
        keys,
        name: sanitize_name(&name),
    })
}

/// Parse and validate the init name and optional token fields. It does not run
/// the expensive KEM step, so the packet loop can reject a bad token first.
pub fn init_meta(init: &[u8]) -> Result<InitMeta<'_>> {
    if init.len() < HS_INIT_FIXED + HS_INIT_META_LEN || init.len() > MAX_INIT_LEN {
        bail!("bad init length");
    }
    if &init[..4] != HS_MAGIC.as_slice() || init[4] != HS_VERSION || init[5] != HS_INIT {
        bail!("bad init header");
    }
    let name_len = init[HS_INIT_FIXED] as usize;
    if name_len == 0 || name_len > MAX_NAME {
        bail!("bad init name length");
    }
    let name_start = HS_INIT_FIXED + 1;
    let token_len_at = name_start + name_len;
    if token_len_at + 2 > init.len() {
        bail!("bad init token length");
    }
    let token_len =
        u16::from_le_bytes(init[token_len_at..token_len_at + 2].try_into().unwrap()) as usize;
    if token_len > join::TOKEN_MAX_LEN {
        bail!("bad join token length");
    }
    let token_start = token_len_at + 2;
    let cookie_len_at = token_start + token_len;
    if cookie_len_at + 1 > init.len() {
        bail!("bad init cookie length");
    }
    let cookie_len = init[cookie_len_at] as usize;
    if cookie_len != 0 && cookie_len != COOKIE_LEN {
        bail!("bad init cookie length");
    }
    let cookie_start = cookie_len_at + 1;
    if cookie_start + cookie_len != init.len() {
        bail!("bad init cookie length");
    }
    let name = std::str::from_utf8(&init[name_start..token_len_at])
        .map_err(|_| anyhow!("name is not UTF-8"))?;
    Ok(InitMeta {
        name,
        token: &init[token_start..cookie_len_at],
        cookie: &init[cookie_start..],
    })
}

/// Verify a join token carried by an init. The handshake name is bound when
/// the token has a subject. The packet loop calls this before allocating a
/// slot or starting ML-KEM.
pub fn verify_init_token(
    init: &[u8],
    public_key: &[u8; join::JOIN_PK_LEN],
    now_unix: u64,
) -> Result<(), u8> {
    let meta = init_meta(init).map_err(|_| REJECT_BAD_TOKEN)?;
    if meta.token.is_empty() {
        return Err(REJECT_BAD_TOKEN);
    }
    join::verify(meta.token, public_key, Some(meta.name), now_unix).map_err(
        |error| match error {
            TokenError::Expired => REJECT_EXPIRED_TOKEN,
            TokenError::NameMismatch => REJECT_NAME_MISMATCH,
            TokenError::Malformed | TokenError::BadSignature => REJECT_BAD_TOKEN,
        },
    )?;
    Ok(())
}

pub fn reject_packet(reason: u8) -> [u8; HS_REJECT_FIXED] {
    let mut out = [0u8; HS_REJECT_FIXED];
    out[..4].copy_from_slice(&HS_MAGIC);
    out[4] = HS_VERSION;
    out[5] = HS_REJECT;
    out[6] = 0;
    out[7] = reason;
    out
}

/// Client side of flight 2. Returns the derived keys, the 40-byte confirm
/// packet, and the server-assigned connection id.
pub fn client_finish(
    state: &ClientHandshake,
    accept: &[u8],
) -> Result<(SessionKeys, Vec<u8>, u32)> {
    if accept.len() != HS_ACCEPT_FIXED
        || &accept[..4] != HS_MAGIC.as_slice()
        || accept[4] != HS_VERSION
        || accept[5] != HS_ACCEPT
    {
        bail!("bad accept packet");
    }
    let conn = u32::from_le_bytes(accept[8..12].try_into().unwrap());
    let nonce_s = &accept[12..28];
    let eph_s = &accept[28..60];
    let confirm_s = &accept[60..92];

    let eph_secret = StaticSecret::from(state.eph_secret);
    let mut server_arr = [0u8; 32];
    server_arr.copy_from_slice(eph_s);
    let server_pk = PublicKey::from(server_arr);
    let ss_e = eph_secret.diffie_hellman(&server_pk);
    if ss_e.as_bytes() == &[0u8; 32] {
        bail!("all-zero X25519 secret");
    }

    let transcript_hash = sha256(&[&state.init, &accept[..60]]);
    let ss = sha3_256(&[LABEL_SS, &state.ss1, ss_e.as_bytes(), &transcript_hash]);
    let salt = sha256(&[&state.nonce_c, nonce_s]);
    let mut okm = [0u8; 96];
    Hkdf::<Sha256>::new(Some(&salt), &ss)
        .expand(LABEL_SESSION, &mut okm)
        .map_err(|_| anyhow!("HKDF length"))?;
    let mut keys = SessionKeys {
        c2s: [0u8; 32],
        s2c: [0u8; 32],
    };
    keys.c2s.copy_from_slice(&okm[..32]);
    keys.s2c.copy_from_slice(&okm[32..64]);
    let mut confirm_key = [0u8; 32];
    confirm_key.copy_from_slice(&okm[64..96]);

    let expected = hmac_sha256(&confirm_key, &[LABEL_CONFIRM_S, &transcript_hash]);
    if !bool::from(confirm_s.ct_eq(&expected)) {
        bail!("server confirmation failed");
    }

    let confirm_c = hmac_sha256(&confirm_key, &[LABEL_CONFIRM_C, &transcript_hash]);
    let mut packet = Vec::with_capacity(HS_CONFIRM_FIXED);
    packet.extend_from_slice(&confirm_header());
    packet.extend_from_slice(&confirm_c);
    Ok((keys, packet, conn))
}

pub fn sanitize_name(name: &str) -> String {
    // MAX_NAME is a byte limit on the wire, so truncate at a character
    // boundary instead of counting chars (20 Greek deltas are 40 bytes).
    let mut out = String::new();
    for c in name.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    if out.is_empty() {
        out.push_str("player");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_public_key_can_be_made_from_the_secret_one() {
        for _ in 0..3 {
            let (public, secret) = xwing::keygen();
            assert_eq!(public_of(&secret).unwrap(), public);
        }
        assert!(public_of(&[0; 32]).is_err());
    }

    #[test]
    fn names_are_utf8_safe_and_bounded() {
        let name = sanitize_name(&"Δ".repeat(20));
        assert!(name.len() <= MAX_NAME, "{} bytes", name.len());
        assert!(name.chars().all(|c| c == 'Δ'));
        assert!(!sanitize_name("\u{1}\u{2}").is_empty());
    }

    #[test]
    fn handshake_roundtrip_derives_one_key_set() {
        let (pk, sk) = xwing::keygen();
        let client = client_init(&pk, "V").unwrap();
        let server = server_accept(&sk, client.init(), 77).unwrap();
        let (keys_client, confirm, conn) = client_finish(&client, server.accept()).unwrap();
        assert_eq!(conn, 77);
        assert!(server.verify_confirm(&confirm));
        assert_eq!(keys_client.c2s, server.keys().c2s);
        assert_eq!(keys_client.s2c, server.keys().s2c);
        assert_eq!(server.name, "V");
    }

    #[test]
    fn wrong_confirm_is_rejected() {
        let (pk, sk) = xwing::keygen();
        let client = client_init(&pk, "V").unwrap();
        let server = server_accept(&sk, client.init(), 1).unwrap();
        let (_, mut confirm, _) = client_finish(&client, server.accept()).unwrap();
        confirm[12] ^= 1;
        assert!(!server.verify_confirm(&confirm));
    }

    #[test]
    fn tampered_accept_is_rejected() {
        let (pk, sk) = xwing::keygen();
        let client = client_init(&pk, "V").unwrap();
        let server = server_accept(&sk, client.init(), 1).unwrap();
        let mut accept = server.accept().to_vec();
        accept[30] ^= 1;
        assert!(client_finish(&client, &accept).is_err());
    }

    #[test]
    fn wrong_server_key_cannot_confirm_the_session() {
        let (pk, _sk) = xwing::keygen();
        let (_other_pk, other_sk) = xwing::keygen();
        let client = client_init(&pk, "V").unwrap();
        // ML-KEM decapsulation is implicitly rejecting: a wrong key yields a
        // pseudorandom secret. The confirmation tag must be what rejects it.
        let server = server_accept(&other_sk, client.init(), 1).unwrap();
        assert!(client_finish(&client, server.accept()).is_err());
    }

    #[test]
    fn join_token_is_checked_before_accept() {
        let (pk, sk) = xwing::keygen();
        let (join_seed, join_pk) = join::generate_keypair().unwrap();
        let now = 1_700_000_000;
        let token = join::issue(&join_seed, Some("V"), 60, now).unwrap();
        let client = client_init_with_token(&pk, "V", Some(&token)).unwrap();
        assert!(verify_init_token(client.init(), &join_pk, now).is_ok());
        assert_eq!(
            verify_init_token(client.init(), &join_pk, now + 61),
            Err(REJECT_EXPIRED_TOKEN)
        );
        let wrong_name = client_init_with_token(&pk, "Other", Some(&token)).unwrap();
        assert_eq!(
            verify_init_token(wrong_name.init(), &join_pk, now + 1),
            Err(REJECT_NAME_MISMATCH)
        );
        let server = server_accept(&sk, client.init(), 7).unwrap();
        assert_eq!(server.name, "V");
    }

    #[test]
    fn missing_token_is_rejected() {
        let (pk, _sk) = xwing::keygen();
        let (_, join_pk) = join::generate_keypair().unwrap();
        let client = client_init(&pk, "V").unwrap();
        assert_eq!(
            verify_init_token(client.init(), &join_pk, 1_700_000_000),
            Err(REJECT_BAD_TOKEN)
        );
    }

    #[test]
    fn cookie_is_bound_to_address_and_time() {
        let secret = [4u8; 32];
        let addr: std::net::SocketAddr = "203.0.113.7:40000".parse().unwrap();
        let other: std::net::SocketAddr = "203.0.113.7:40001".parse().unwrap();
        let now = 1_700_000_000;
        let cookie = cookie_for(&secret, addr, now);
        assert!(verify_cookie(&secret, &cookie, addr, now));
        assert!(verify_cookie(
            &secret,
            &cookie,
            addr,
            now + COOKIE_SLOT_SECS - 1
        ));
        assert!(verify_cookie(
            &secret,
            &cookie,
            addr,
            now + COOKIE_SLOT_SECS
        ));
        assert!(!verify_cookie(&secret, &cookie, other, now));
        assert!(!verify_cookie(
            &secret,
            &cookie,
            addr,
            now + 2 * COOKIE_SLOT_SECS
        ));
        assert!(!verify_cookie(&[5u8; 32], &cookie, addr, now));
    }

    #[test]
    fn challenge_roundtrip_and_init_cookie() {
        let (pk, sk) = xwing::keygen();
        let mut client = client_init(&pk, "V").unwrap();
        let before = client.init().len();
        let addr: std::net::SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let secret = [8u8; 32];
        let challenge = cookie_challenge(&secret, addr, 1_700_000_000);
        let cookie = parse_cookie_challenge(&challenge).unwrap();
        assert!(verify_cookie(&secret, &cookie, addr, 1_700_000_001));
        client.set_cookie(cookie);
        assert_eq!(client.init().len(), before + COOKIE_LEN);
        let meta = init_meta(client.init()).unwrap();
        assert_eq!(meta.cookie, &cookie[..]);
        let server = server_accept(&sk, client.init(), 3).unwrap();
        let (_, confirm, _) = client_finish(&client, server.accept()).unwrap();
        assert!(server.verify_confirm(&confirm));
    }

    #[test]
    fn init_without_cookie_parses_and_has_an_empty_field() {
        let (pk, _) = xwing::keygen();
        let client = client_init(&pk, "V").unwrap();
        let meta = init_meta(client.init()).unwrap();
        assert!(meta.cookie.is_empty());
    }

    #[test]
    fn init_fits_one_datagram() {
        let (pk, _sk) = xwing::keygen();
        let (join_seed, _) = join::generate_keypair().unwrap();
        let token = join::issue(&join_seed, None, 60, 1_700_000_000).unwrap();
        let client = client_init_with_token(&pk, "a-very-long-player-name", Some(&token)).unwrap();
        assert!(client.init().len() < 1400);
    }
}
