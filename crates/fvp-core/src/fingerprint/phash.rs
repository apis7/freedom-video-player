//! dHash (difference hash) helpers that need no image decoding: compare,
//! parse and format the 64-bit hashes stored in a `.free` fingerprint.
//! Computing a hash from a frame lives in the desktop app (it needs an
//! image decoder); the website only ever compares stored hashes.

/// Hamming distance between two 64-bit dHashes (number of differing bits).
/// 0 = identical visual content, 64 = totally different. Per dHash research,
/// distances under ~10 typically indicate the same source.
pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

pub fn parse_hex_hash(s: &str) -> Option<u64> {
    u64::from_str_radix(s, 16).ok()
}

pub fn format_hash(h: u64) -> String {
    format!("{h:016x}")
}
