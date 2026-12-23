//! ChaCha20-Poly1305 (RFC 8439) for the records of the game wire and of the
//! zone links.
//!
//! The bytes are the same whoever computes them; the time is not. A server
//! with 60,000 players seals and opens hundreds of thousands of small records a
//! second, and most of what the `chacha20poly1305` crate did for a record of
//! 120 bytes was preparing its vector code. `ring` computes cipher and tag in
//! one pass: 0.24 instead of 0.56 µs for a player's input, 0.8 instead of
//! 2.5 µs for a full datagram (and the build flag `poly1305_force_soft` no
//! longer matters for them).

use ring::aead::{Aad, LessSafeKey, Nonce, Tag, UnboundKey, CHACHA20_POLY1305};

pub const TAG_LEN: usize = 16;

/// One key. The caller never uses a nonce twice with it.
#[derive(Clone)]
pub struct Cipher(LessSafeKey);

impl Cipher {
    pub fn new(key: &[u8; 32]) -> Self {
        Self(LessSafeKey::new(
            UnboundKey::new(&CHACHA20_POLY1305, key).expect("32-byte key"),
        ))
    }

    /// Encrypts `data` in place and returns its tag.
    pub fn seal(&self, nonce: [u8; 12], aad: &[u8], data: &mut [u8]) -> Option<[u8; TAG_LEN]> {
        let tag = self
            .0
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad), data)
            .ok()?;
        tag.as_ref().try_into().ok()
    }

    /// Decrypts `data` in place. False, and `data` worth nothing, when the tag
    /// does not fit.
    #[must_use]
    pub fn open(&self, nonce: [u8; 12], aad: &[u8], data: &mut [u8], tag: [u8; TAG_LEN]) -> bool {
        self.0
            .open_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                Tag::from(tag),
                data,
                0..,
            )
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chacha20poly1305::aead::{AeadInPlace, KeyInit};
    use chacha20poly1305::ChaCha20Poly1305;

    /// Servers and games of older versions use the other implementation.
    #[test]
    fn the_records_are_the_ones_the_older_builds_make() {
        for len in [0usize, 1, 15, 16, 17, 63, 64, 65, 120, 255, 256, 257, 1_163, 70_000] {
            let key: [u8; 32] = std::array::from_fn(|i| (i * 7 + len) as u8);
            let nonce: [u8; 12] = std::array::from_fn(|i| (i * 13 + len) as u8);
            let aad: Vec<u8> = (0..21).map(|i| (i * 3) as u8).collect();
            let plain: Vec<u8> = (0..len).map(|i| (i * 31 >> 2) as u8).collect();
            let old = ChaCha20Poly1305::new((&key).into());
            let new = Cipher::new(&key);
            let (mut a, mut b) = (plain.clone(), plain.clone());
            let tag_old: [u8; 16] = old.encrypt_in_place_detached((&nonce).into(), &aad, &mut a).unwrap().into();
            let tag_new = new.seal(nonce, &aad, &mut b).unwrap();
            assert_eq!((&a, tag_old), (&b, tag_new), "{len} bytes");
            assert!(new.open(nonce, &aad, &mut a, tag_old));
            assert_eq!(a, plain);
            old.decrypt_in_place_detached((&nonce).into(), &aad, &mut b, (&tag_new).into()).unwrap();
            assert_eq!(b, plain);
            // A changed tag, header or byte is refused.
            let tag = new.seal(nonce, &aad, &mut a).unwrap();
            let mut wrong = tag;
            wrong[3] ^= 1;
            assert!(!new.open(nonce, &aad, &mut a.clone(), wrong));
            assert!(!new.open(nonce, &aad[1..], &mut a.clone(), tag));
            if len > 0 {
                let mut changed = a.clone();
                changed[len / 2] ^= 0x40;
                assert!(!new.open(nonce, &aad, &mut changed, tag));
            }
        }
    }
}
