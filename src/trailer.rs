//! On-disk format.
//!
//! Every device block holds one payload sector of P bytes (P = 512, 1024, 2048 or 4096),
//! followed by a 16-byte trailer; the rest of the block is zero:
//!
//! | offset | bytes | content                                          |
//! |-------:|------:|--------------------------------------------------|
//! | 0      | P     | payload                                          |
//! | P      | 8     | LBA of the device block, little endian           |
//! | P + 8  | 4     | CRC32C over the payload and the 8 LBA bytes, LE  |
//! | P + 12 | 4     | magic 0x53570002, LE                             |
//! | P + 16 | rest  | zero                                             |
//!
//! A block of only zero bytes is valid and reads as a zero payload ("unwritten"), so a
//! drive that was zeroed or deallocated (LBPRZ=1) is ready for use.

pub const MAGIC: u32 = 0x5357_0002;
pub const TRAILER: usize = 16;

/// Device block size and the payload it carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub block: usize,
    pub payload: usize,
}

/// Why a device block was rejected on read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Payload or trailer changed after it was written.
    Crc,
    /// A valid block, but written for another LBA (misdirected or lost write).
    Lba { stored: u64 },
    /// Neither a sectorwrap block nor all zero: foreign data.
    Foreign,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Crc => f.write_str("CRC32C mismatch"),
            Fault::Lba { stored } => write!(f, "block was written for LBA {stored}"),
            Fault::Foreign => f.write_str("not written by sectorwrap (no trailer)"),
        }
    }
}

impl Geometry {
    /// The payload is the largest power of two from 512 to 4096 that leaves room for the
    /// trailer. Block sizes that are themselves powers of two are refused: Linux uses those
    /// disks directly.
    pub fn new(block: usize) -> Option<Self> {
        if block.is_power_of_two() || block < 512 + TRAILER {
            return None;
        }
        let payload = [4096, 2048, 1024, 512]
            .into_iter()
            .find(|p| p + TRAILER <= block)?;
        Some(Self { block, payload })
    }

    /// Write `payload` (whole sectors) as device blocks starting at `lba` into `raw`.
    pub fn encode(&self, lba: u64, payload: &[u8], raw: &mut [u8]) {
        for (i, (src, dst)) in payload
            .chunks_exact(self.payload)
            .zip(raw.chunks_exact_mut(self.block))
            .enumerate()
        {
            let lba = lba + i as u64;
            let (data, tail) = dst.split_at_mut(self.payload);
            data.copy_from_slice(src);
            tail[0..8].copy_from_slice(&lba.to_le_bytes());
            let crc = crc32c(crc32c(0, src), &lba.to_le_bytes());
            tail[8..12].copy_from_slice(&crc.to_le_bytes());
            tail[12..16].copy_from_slice(&MAGIC.to_le_bytes());
            tail[TRAILER..].fill(0);
        }
    }

    /// Check the device blocks in `raw`, read from `lba` on, and copy their payload. On a fault
    /// returns the LBA of the first bad block.
    pub fn decode(&self, lba: u64, raw: &[u8], payload: &mut [u8]) -> Result<(), (u64, Fault)> {
        for (i, (src, dst)) in raw
            .chunks_exact(self.block)
            .zip(payload.chunks_exact_mut(self.payload))
            .enumerate()
        {
            let lba = lba + i as u64;
            let (data, tail) = src.split_at(self.payload);
            let word = |at: usize| u32::from_le_bytes(tail[at..at + 4].try_into().unwrap());
            if word(12) != MAGIC {
                if src.iter().all(|b| *b == 0) {
                    dst.fill(0);
                    continue;
                }
                return Err((lba, Fault::Foreign));
            }
            let stored = u64::from_le_bytes(tail[0..8].try_into().unwrap());
            if crc32c(crc32c(0, data), &tail[0..8]) != word(8) {
                return Err((lba, Fault::Crc));
            }
            if stored != lba {
                return Err((lba, Fault::Lba { stored }));
            }
            dst.copy_from_slice(data);
        }
        Ok(())
    }
}

/// CRC32C (Castagnoli). `crc32c(crc32c(0, a), b)` equals the CRC of `a` followed by `b`.
pub fn crc32c(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the CPU supports SSE4.2, checked above.
        return !unsafe { crc32c_sse42(!crc, data) };
    }
    !crc32c_table(!crc, data)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(mut state: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u64, _mm_crc32_u8};
    let mut words = data.chunks_exact(8);
    let mut state64 = u64::from(state);
    for word in &mut words {
        state64 = _mm_crc32_u64(state64, u64::from_le_bytes(word.try_into().unwrap()));
    }
    state = state64 as u32;
    for byte in words.remainder() {
        state = _mm_crc32_u8(state, *byte);
    }
    state
}

fn crc32c_table(mut state: u32, data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut value = i as u32;
            let mut bit = 0;
            while bit < 8 {
                value = if value & 1 != 0 {
                    (value >> 1) ^ 0x82f6_3b78
                } else {
                    value >> 1
                };
                bit += 1;
            }
            table[i] = value;
            i += 1;
        }
        table
    };
    for byte in data {
        state = TABLE[((state ^ u32::from(*byte)) & 0xff) as usize] ^ (state >> 8);
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_values() {
        assert_eq!(crc32c(0, b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(crc32c(0, b"1234"), b"56789"), 0xe306_9283);
        let data: Vec<u8> = (0..1031u32).map(|i| (i * 31 + 7) as u8).collect();
        assert_eq!(crc32c(0, &data), !crc32c_table(!0, &data));
    }

    /// Value computed independently from the format definition (Python reference code); it pins
    /// the on-disk format.
    #[test]
    fn trailer_golden_vector() {
        let g = Geometry::new(528).unwrap();
        let mut raw = [0xffu8; 528];
        g.encode(0x0102, &[0xab; 512], &mut raw);
        assert_eq!(&raw[512..520], &0x0102u64.to_le_bytes());
        assert_eq!(
            u32::from_le_bytes(raw[520..524].try_into().unwrap()),
            GOLDEN_CRC
        );
        assert_eq!(&raw[524..528], &[0x02, 0x00, 0x57, 0x53]);
    }
    const GOLDEN_CRC: u32 = 0x346e_1fd6;

    #[test]
    fn geometries() {
        let g = |b| Geometry::new(b).map(|g| g.payload);
        assert_eq!(g(528), Some(512));
        assert_eq!(g(520), None);
        assert_eq!(g(512), None);
        assert_eq!(g(4096), None);
        assert_eq!(g(4160), Some(4096));
        assert_eq!(g(4224), Some(4096));
        assert_eq!(g(1040), Some(1024));
    }

    #[test]
    fn round_trip_and_faults() {
        for block in [528, 4224] {
            let g = Geometry::new(block).unwrap();
            let payload: Vec<u8> = (0..g.payload * 3).map(|i| (i * 13) as u8).collect();
            let mut raw = vec![0x55; block * 3];
            g.encode(40, &payload, &mut raw);
            assert!(raw[g.payload + TRAILER..block].iter().all(|b| *b == 0));
            let mut back = vec![0; payload.len()];
            g.decode(40, &raw, &mut back).unwrap();
            assert_eq!(back, payload);
            // misdirected: the same blocks read at another LBA
            assert_eq!(
                g.decode(41, &raw, &mut back),
                Err((41, Fault::Lba { stored: 40 }))
            );
            // payload bit and stored CRC bit
            for at in [7, g.payload + 9] {
                let mut bad = raw.clone();
                bad[block + at] ^= 1;
                assert_eq!(g.decode(40, &bad, &mut back), Err((41, Fault::Crc)));
            }
            // foreign data and an all-zero (unwritten) block
            let mut bad = raw.clone();
            bad[2 * block..].fill(0);
            g.decode(40, &bad, &mut back).unwrap();
            assert!(back[2 * g.payload..].iter().all(|b| *b == 0));
            bad[2 * block + 5] = 1;
            assert_eq!(g.decode(40, &bad, &mut back), Err((42, Fault::Foreign)));
        }
    }
}
