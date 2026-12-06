//! FNV-1a 128-bit hashing for stable, non-cryptographic digests (Board snapshots, the embedded
//! skill distribution fingerprint). Variable-length inputs are length-prefixed so adjacent
//! fields cannot collide by shifting bytes between them.

pub(crate) struct Fnv1a128(u128);

impl Fnv1a128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;

    pub(crate) fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u128::from(b);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    pub(crate) fn hash_u8(&mut self, v: u8) {
        self.write(&[v]);
    }

    pub(crate) fn hash_i64(&mut self, v: i64) {
        self.write(&v.to_le_bytes());
    }

    pub(crate) fn hash_opt_i64(&mut self, v: Option<i64>) {
        match v {
            Some(n) => {
                self.hash_u8(1);
                self.hash_i64(n);
            }
            None => self.hash_u8(0),
        }
    }

    /// Length-prefixed (`u64` little-endian) bytes.
    pub(crate) fn hash_bytes(&mut self, bytes: &[u8]) {
        let len = bytes.len() as u64;
        self.write(&len.to_le_bytes());
        self.write(bytes);
    }

    pub(crate) fn hash_str(&mut self, s: &str) {
        self.hash_bytes(s.as_bytes());
    }

    pub(crate) fn hash_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.hash_u8(1);
                self.hash_str(v);
            }
            None => self.hash_u8(0),
        }
    }

    pub(crate) fn finish(self) -> u128 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors() {
        // Published FNV-1a 128 test vectors.
        assert_eq!(Fnv1a128::new().finish(), 0x6c62272e07bb014262b821756295c58d);
        let mut h = Fnv1a128::new();
        h.write(b"a");
        assert_eq!(h.finish(), 0xd228cb696f1a8caf78912b704e4a8964);
    }
}
