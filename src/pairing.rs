// Approval instead of a typed key. Each PC makes a secret identity once. Two PCs
// combine their identities (X25519) into a key only they know, and the person approves
// the other PC with a click. A 4-digit code shown on both screens lets them check that
// they are talking to each other.

use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

pub fn new_identity() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    to_hex(&b)
}

pub fn identity_ok(hex: &str) -> bool {
    from_hex32(hex).is_some()
}

fn secret(identity: &str) -> StaticSecret {
    StaticSecret::from(from_hex32(identity).unwrap_or([7u8; 32]))
}

pub fn my_public(identity: &str) -> [u8; 32] {
    *PublicKey::from(&secret(identity)).as_bytes()
}

/// The link key for this pair of PCs (the same on both sides).
pub fn link_key(identity: &str, their_public: &[u8; 32]) -> [u8; 32] {
    let mine = my_public(identity);
    let shared = secret(identity).diffie_hellman(&PublicKey::from(*their_public));
    let (a, b) = if mine <= *their_public { (mine, *their_public) } else { (*their_public, mine) };
    let mut h = Sha256::new();
    h.update(b"mouse-bridge/pair/v1");
    h.update(shared.as_bytes());
    h.update(a);
    h.update(b);
    h.finalize().into()
}

/// 4 digits both screens show while approving.
pub fn code(link_key: &[u8; 32]) -> String {
    let n = u32::from_le_bytes([link_key[0], link_key[1], link_key[2], link_key[3]]) % 10_000;
    format!("{n:04}")
}

pub fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn from_hex32(s: &str) -> Option<[u8; 32]> {
    let s = s.trim();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_get_the_same_key_and_code() {
        let a = new_identity();
        let b = new_identity();
        let ka = link_key(&a, &my_public(&b));
        let kb = link_key(&b, &my_public(&a));
        assert_eq!(ka, kb);
        assert_eq!(code(&ka), code(&kb));
        let c = new_identity();
        assert_ne!(link_key(&a, &my_public(&c)), ka);
    }
}
