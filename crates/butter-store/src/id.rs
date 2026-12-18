use std::fmt;

use crate::object::ObjectKind;

/// The BLAKE3 hash that names an object in the store.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId([u8; ObjectId::LEN]);

impl ObjectId {
    pub const LEN: usize = 32;

    /// The ID of the virtual root commit, which every history starts from.
    pub const ROOT: ObjectId = ObjectId([0; Self::LEN]);

    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// Hashes an object's kind and encoded body. Including the kind keeps a
    /// blob from ever having the same ID as a tree with the same bytes.
    pub fn hash(kind: ObjectKind, body: &[u8]) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(kind.name().as_bytes());
        hasher.update(&[0]);
        hasher.update(body);
        Self(*hasher.finalize().as_bytes())
    }

    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        hex_decode(hex).map(Self)
    }
}

/// Hashes object IDs for hash tables. An ID is already a hash of its
/// object, so its first bytes are mixed with a seed that differs each run,
/// which keeps someone who chooses objects from choosing their buckets.
#[derive(Clone)]
pub struct IdHashBuilder {
    seed: u64,
}

impl Default for IdHashBuilder {
    fn default() -> Self {
        let mut seed = [0u8; 8];
        getrandom::fill(&mut seed).expect("the operating system's random number generator failed");
        IdHashBuilder {
            seed: u64::from_ne_bytes(seed),
        }
    }
}

impl std::hash::BuildHasher for IdHashBuilder {
    type Hasher = IdHasher;

    fn build_hasher(&self) -> IdHasher {
        IdHasher {
            seed: self.seed,
            value: 0,
        }
    }
}

pub struct IdHasher {
    seed: u64,
    value: u64,
}

impl std::hash::Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        let mut first = [0u8; 8];
        let taken = bytes.len().min(8);
        first[..taken].copy_from_slice(&bytes[..taken]);
        self.value = (u64::from_le_bytes(first) ^ self.seed).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    // An array's length says nothing an ID's bytes don't.
    fn write_usize(&mut self, _: usize) {}

    fn finish(&self) -> u64 {
        self.value ^ (self.value >> 32)
    }
}

/// A map keyed by object IDs.
pub type IdMap<V> = std::collections::HashMap<ObjectId, V, IdHashBuilder>;
/// A set of object IDs.
pub type IdSet = std::collections::HashSet<ObjectId, IdHashBuilder>;

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({self})")
    }
}

/// A random ID that stays the same when a commit is rewritten.
///
/// Change IDs are written with the letters `k` to `z` instead of hex digits,
/// so they never look like a commit ID.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChangeId([u8; ChangeId::LEN]);

impl ChangeId {
    pub const LEN: usize = 16;

    /// The change ID of the virtual root commit.
    pub const ROOT: ChangeId = ChangeId([0; Self::LEN]);

    pub const fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    pub fn random() -> Self {
        let mut bytes = [0; Self::LEN];
        getrandom::fill(&mut bytes).expect("the operating system's random number generator failed");
        Self(bytes)
    }

    pub fn to_letters(&self) -> String {
        hex_encode(&self.0)
            .chars()
            .map(hex_digit_to_letter)
            .collect()
    }

    pub fn from_letters(letters: &str) -> Option<Self> {
        let hex: Option<String> = letters.chars().map(letter_to_hex_digit).collect();
        hex_decode(&hex?).map(Self)
    }
}

impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_letters())
    }
}

impl fmt::Debug for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChangeId({self})")
    }
}

/// Maps hex digit `0` to `z` and `f` to `k`.
pub fn hex_digit_to_letter(digit: char) -> char {
    let value = digit.to_digit(16).expect("hex_encode returns hex digits") as u8;
    char::from(b'z' - value)
}

/// The inverse of [`hex_digit_to_letter`].
pub fn letter_to_hex_digit(letter: char) -> Option<char> {
    match letter {
        'k'..='z' => char::from_digit(u32::from(b'z' - letter as u8), 16),
        _ => None,
    }
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

fn hex_encode(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0xf)]));
    }
    hex
}

fn hex_decode<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let mut bytes = [0; N];
    for (byte, pair) in bytes.iter_mut().zip(hex.as_bytes().as_chunks::<2>().0) {
        let high = char::from(pair[0]).to_digit(16)?;
        let low = char::from(pair[1]).to_digit(16)?;
        *byte = (high * 16 + low) as u8;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_id_hex_round_trips() {
        let id = ObjectId::hash(ObjectKind::Blob, b"hello");
        assert_eq!(ObjectId::from_hex(&id.to_hex()), Some(id));
        assert_eq!(ObjectId::from_hex("abc"), None);
        assert_eq!(ObjectId::from_hex(&"g".repeat(64)), None);
    }

    #[test]
    fn hash_depends_on_kind() {
        assert_ne!(
            ObjectId::hash(ObjectKind::Blob, b"same"),
            ObjectId::hash(ObjectKind::Tree, b"same")
        );
    }

    #[test]
    fn change_id_uses_letters_k_to_z() {
        let id = ChangeId::random();
        let letters = id.to_letters();
        assert_eq!(letters.len(), 32);
        assert!(letters.chars().all(|c| ('k'..='z').contains(&c)));
        assert_eq!(ChangeId::from_letters(&letters), Some(id));
        assert_eq!(ChangeId::ROOT.to_letters(), "z".repeat(32));
        assert_eq!(ChangeId::from_letters("abc"), None);
    }
}
