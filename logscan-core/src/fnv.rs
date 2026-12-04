//! FNV-1a: a tiny, fast, *stable* hash.
//!
//! `std`'s `DefaultHasher` is not guaranteed to give the same output across Rust
//! versions, and pattern ids must stay the same between runs so that
//! `logscan show <id>` finds the pattern `logscan summarize` printed.

pub(crate) struct Fnv(u64);

impl Fnv {
    pub(crate) fn new() -> Self {
        Fnv(0xcbf2_9ce4_8422_2325)
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    pub(crate) fn finish(&self) -> u64 {
        self.0
    }
}
