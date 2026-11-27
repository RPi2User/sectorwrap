use std::io;
use thiserror::Error;

#[cfg(target_os = "linux")]
pub mod sgio;
pub mod ublk;

/// Trailer format version 2 ("SW" 0x02). Replaces the BCH profile of version 1.
pub const TRAILER_MAGIC: u32 = 0x5357_0002;
/// Bytes used by the trailer at the start of the hidden tail of every sector.
pub const TRAILER_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    /// Native 512-byte media: no hidden bytes, no validation.
    None,
    /// Trailer v2 after the payload: LBA (u64 LE), CRC32C (u32 LE), magic (u32 LE).
    /// The CRC covers the payload and the stored LBA. Remaining tail bytes are zero.
    /// A sector of only zero bytes is valid and reads as a zero payload.
    TrailerV2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub physical_bytes: usize,
    pub payload_bytes: usize,
    pub protection: Protection,
}

#[derive(Debug, Error)]
pub enum FormatError {
    #[error("physical sector must be at least 512 bytes")]
    TooSmall,
    #[error("physical sector size {0} is not supported (need 512 or a tail of at least 16 bytes)")]
    Unsupported(usize),
}

impl Geometry {
    pub fn for_sector_size(physical_bytes: usize) -> Result<Self, FormatError> {
        if physical_bytes < 512 {
            return Err(FormatError::TooSmall);
        }
        if physical_bytes == 512 {
            return Ok(Self {
                physical_bytes,
                payload_bytes: 512,
                protection: Protection::None,
            });
        }
        let payload_bytes = physical_bytes / 512 * 512;
        if physical_bytes - payload_bytes < TRAILER_BYTES {
            return Err(FormatError::Unsupported(physical_bytes));
        }
        Ok(Self {
            physical_bytes,
            payload_bytes,
            protection: Protection::TrailerV2,
        })
    }

    pub fn tail_bytes(self) -> usize {
        self.physical_bytes - self.payload_bytes
    }
}

#[derive(Debug, Error)]
pub enum SectorError {
    #[error("buffer length {actual} does not match sector size {expected}")]
    InvalidSectorLength { actual: usize, expected: usize },
    #[error("sector {lba}: stored LBA {stored} does not match requested LBA")]
    LbaMismatch { lba: u64, stored: u64 },
    #[error("sector {lba}: CRC32C mismatch")]
    CrcMismatch { lba: u64 },
    #[error("sector {lba}: not written by sectorwrap (bad trailer magic)")]
    BadMagic { lba: u64 },
    #[error("invalid request alignment")]
    Unaligned,
    #[error("request is outside the backend geometry")]
    OutOfRange,
    #[error("discard is not supported by this backend")]
    UnsupportedOperation,
    #[error("backend I/O error: {0}")]
    Io(#[from] io::Error),
}

fn trailer_crc(payload: &[u8], lba: u64) -> u32 {
    crc32c::crc32c_append(crc32c::crc32c(payload), &lba.to_le_bytes())
}

impl Geometry {
    /// Encode one logical sector into `out` (`physical_bytes` long). No allocation.
    pub fn encode_sector_into(
        &self,
        lba: u64,
        payload: &[u8],
        out: &mut [u8],
    ) -> Result<(), SectorError> {
        if payload.len() != self.payload_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: payload.len(),
                expected: self.payload_bytes,
            });
        }
        if out.len() != self.physical_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: out.len(),
                expected: self.physical_bytes,
            });
        }
        out[..self.payload_bytes].copy_from_slice(payload);
        if self.protection == Protection::TrailerV2 {
            let tail = &mut out[self.payload_bytes..];
            tail.fill(0);
            tail[0..8].copy_from_slice(&lba.to_le_bytes());
            tail[8..12].copy_from_slice(&trailer_crc(payload, lba).to_le_bytes());
            tail[12..16].copy_from_slice(&TRAILER_MAGIC.to_le_bytes());
        }
        Ok(())
    }

    /// Validate one physical sector and copy its payload to `out`. No allocation.
    pub fn decode_sector_into(
        &self,
        lba: u64,
        sector: &[u8],
        out: &mut [u8],
    ) -> Result<(), SectorError> {
        if sector.len() != self.physical_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: sector.len(),
                expected: self.physical_bytes,
            });
        }
        if out.len() != self.payload_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: out.len(),
                expected: self.payload_bytes,
            });
        }
        let payload = &sector[..self.payload_bytes];
        if self.protection == Protection::TrailerV2 {
            let tail = &sector[self.payload_bytes..];
            let stored_lba = u64::from_le_bytes(tail[0..8].try_into().unwrap());
            let stored_crc = u32::from_le_bytes(tail[8..12].try_into().unwrap());
            let magic = u32::from_le_bytes(tail[12..16].try_into().unwrap());
            if magic != TRAILER_MAGIC {
                if sector.iter().all(|byte| *byte == 0) {
                    out.fill(0);
                    return Ok(());
                }
                return Err(SectorError::BadMagic { lba });
            }
            if trailer_crc(payload, stored_lba) != stored_crc {
                return Err(SectorError::CrcMismatch { lba });
            }
            if stored_lba != lba {
                return Err(SectorError::LbaMismatch {
                    lba,
                    stored: stored_lba,
                });
            }
        }
        out.copy_from_slice(payload);
        Ok(())
    }

    pub fn encode_sector(&self, lba: u64, payload: &[u8]) -> Result<Vec<u8>, SectorError> {
        let mut sector = vec![0; self.physical_bytes];
        self.encode_sector_into(lba, payload, &mut sector)?;
        Ok(sector)
    }

    pub fn decode_sector(&self, lba: u64, sector: &[u8]) -> Result<Vec<u8>, SectorError> {
        let mut payload = vec![0; self.payload_bytes];
        self.decode_sector_into(lba, sector, &mut payload)?;
        Ok(payload)
    }

    /// Encode `payload.len() / payload_bytes` consecutive sectors starting at `first_lba`.
    pub fn encode_run(
        &self,
        first_lba: u64,
        payload: &[u8],
        raw: &mut [u8],
    ) -> Result<(), SectorError> {
        if payload.is_empty() || !payload.len().is_multiple_of(self.payload_bytes) {
            return Err(SectorError::Unaligned);
        }
        let count = payload.len() / self.payload_bytes;
        if raw.len() != count * self.physical_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: raw.len(),
                expected: count * self.physical_bytes,
            });
        }
        for (index, (src, dst)) in payload
            .chunks_exact(self.payload_bytes)
            .zip(raw.chunks_exact_mut(self.physical_bytes))
            .enumerate()
        {
            self.encode_sector_into(first_lba + index as u64, src, dst)?;
        }
        Ok(())
    }

    /// Validate and strip `raw.len() / physical_bytes` consecutive sectors.
    pub fn decode_run(
        &self,
        first_lba: u64,
        raw: &[u8],
        payload: &mut [u8],
    ) -> Result<(), SectorError> {
        if raw.is_empty() || !raw.len().is_multiple_of(self.physical_bytes) {
            return Err(SectorError::Unaligned);
        }
        let count = raw.len() / self.physical_bytes;
        if payload.len() != count * self.payload_bytes {
            return Err(SectorError::InvalidSectorLength {
                actual: payload.len(),
                expected: count * self.payload_bytes,
            });
        }
        for (index, (src, dst)) in raw
            .chunks_exact(self.physical_bytes)
            .zip(payload.chunks_exact_mut(self.payload_bytes))
            .enumerate()
        {
            self.decode_sector_into(first_lba + index as u64, src, dst)?;
        }
        Ok(())
    }
}

pub trait Backend {
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), SectorError>;
    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), SectorError>;
    fn flush(&mut self) -> Result<(), SectorError>;

    fn read_sectors(
        &mut self,
        lba: u64,
        out: &mut [u8],
        sector_bytes: usize,
    ) -> Result<(), SectorError> {
        if sector_bytes == 0 || !out.len().is_multiple_of(sector_bytes) {
            return Err(SectorError::Unaligned);
        }
        for (index, chunk) in out.chunks_exact_mut(sector_bytes).enumerate() {
            self.read_sector(lba + index as u64, chunk)?;
        }
        Ok(())
    }

    fn write_sectors(
        &mut self,
        lba: u64,
        data: &[u8],
        sector_bytes: usize,
    ) -> Result<(), SectorError> {
        if sector_bytes == 0 || !data.len().is_multiple_of(sector_bytes) {
            return Err(SectorError::Unaligned);
        }
        for (index, chunk) in data.chunks_exact(sector_bytes).enumerate() {
            self.write_sector(lba + index as u64, chunk)?;
        }
        Ok(())
    }
}

pub struct SectorMapper<B> {
    pub geometry: Geometry,
    pub backend: B,
}

impl<B: Backend> SectorMapper<B> {
    pub fn read(&mut self, offset: u64, out: &mut [u8]) -> Result<(), SectorError> {
        self.check_request(offset, out.len())?;
        self.backend.read_sectors(
            offset / self.geometry.payload_bytes as u64,
            out,
            self.geometry.payload_bytes,
        )
    }

    pub fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), SectorError> {
        self.check_request(offset, data.len())?;
        self.backend.write_sectors(
            offset / self.geometry.payload_bytes as u64,
            data,
            self.geometry.payload_bytes,
        )
    }

    pub fn flush(&mut self) -> Result<(), SectorError> {
        self.backend.flush()
    }

    fn check_request(&self, offset: u64, len: usize) -> Result<(), SectorError> {
        if !offset.is_multiple_of(self.geometry.payload_bytes as u64)
            || len == 0
            || !len.is_multiple_of(self.geometry.payload_bytes)
        {
            return Err(SectorError::Unaligned);
        }
        Ok(())
    }
}

pub struct MockBackend {
    geometry: Geometry,
    image: Vec<u8>,
}

impl MockBackend {
    pub fn new(geometry: Geometry, sectors: usize) -> Self {
        Self {
            geometry,
            image: vec![0; geometry.physical_bytes * sectors],
        }
    }

    pub fn raw_sector_mut(&mut self, lba: usize) -> Option<&mut [u8]> {
        let start = lba.checked_mul(self.geometry.physical_bytes)?;
        self.image
            .get_mut(start..start + self.geometry.physical_bytes)
    }
}

impl Backend for MockBackend {
    fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), SectorError> {
        let start = usize::try_from(lba)
            .ok()
            .and_then(|n| n.checked_mul(self.geometry.physical_bytes))
            .ok_or(SectorError::OutOfRange)?;
        let raw = self
            .image
            .get(start..start + self.geometry.physical_bytes)
            .ok_or(SectorError::OutOfRange)?;
        self.geometry.decode_sector_into(lba, raw, out)
    }

    fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), SectorError> {
        let encoded = self.geometry.encode_sector(lba, data)?;
        let start = usize::try_from(lba)
            .ok()
            .and_then(|n| n.checked_mul(self.geometry.physical_bytes))
            .ok_or(SectorError::OutOfRange)?;
        let raw = self
            .image
            .get_mut(start..start + self.geometry.physical_bytes)
            .ok_or(SectorError::OutOfRange)?;
        raw.copy_from_slice(&encoded);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), SectorError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_geometries() {
        let g512 = Geometry::for_sector_size(512).unwrap();
        assert_eq!(g512.protection, Protection::None);
        let g528 = Geometry::for_sector_size(528).unwrap();
        assert_eq!((g528.payload_bytes, g528.tail_bytes()), (512, 16));
        assert_eq!(g528.protection, Protection::TrailerV2);
        let g4224 = Geometry::for_sector_size(4224).unwrap();
        assert_eq!((g4224.payload_bytes, g4224.tail_bytes()), (4096, 128));
        assert!(Geometry::for_sector_size(520).is_err());
        assert!(Geometry::for_sector_size(513).is_err());
        assert!(Geometry::for_sector_size(256).is_err());
    }

    #[test]
    fn trailer_layout_is_stable() {
        let g = Geometry::for_sector_size(528).unwrap();
        let sector = g.encode_sector(0x0102, &[0xab; 512]).unwrap();
        assert_eq!(&sector[512..520], &0x0102u64.to_le_bytes());
        assert_eq!(&sector[524..528], &TRAILER_MAGIC.to_le_bytes());
        // CRC32C test vector: crc32c("123456789") = 0xe3069283
        assert_eq!(crc32c::crc32c(b"123456789"), 0xe306_9283);
    }

    #[test]
    fn mock_round_trip_and_lba_detection() {
        let g = Geometry::for_sector_size(528).unwrap();
        let mut b = MockBackend::new(g, 2);
        let data = vec![0x42; g.payload_bytes];
        b.write_sector(1, &data).unwrap();
        let mut out = vec![0; g.payload_bytes];
        b.read_sector(1, &mut out).unwrap();
        assert_eq!(out, data);
        // a sector written for another LBA (misdirected write) is detected
        let moved = b.raw_sector_mut(1).unwrap().to_vec();
        b.raw_sector_mut(0).unwrap().copy_from_slice(&moved);
        assert!(matches!(
            b.read_sector(0, &mut out),
            Err(SectorError::LbaMismatch { lba: 0, stored: 1 })
        ));
    }

    #[test]
    fn detects_payload_and_trailer_corruption() {
        for size in [528, 4224] {
            let g = Geometry::for_sector_size(size).unwrap();
            let mut b = MockBackend::new(g, 1);
            let mut out = vec![0; g.payload_bytes];
            b.write_sector(0, &vec![7; g.payload_bytes]).unwrap();
            b.raw_sector_mut(0).unwrap()[3] ^= 1;
            assert!(matches!(
                b.read_sector(0, &mut out),
                Err(SectorError::CrcMismatch { .. })
            ));
            b.write_sector(0, &vec![7; g.payload_bytes]).unwrap();
            b.raw_sector_mut(0).unwrap()[g.payload_bytes + 9] ^= 1;
            assert!(matches!(
                b.read_sector(0, &mut out),
                Err(SectorError::CrcMismatch { .. })
            ));
        }
    }

    #[test]
    fn zero_sector_is_unwritten_but_garbage_is_rejected() {
        let g = Geometry::for_sector_size(528).unwrap();
        let mut b = MockBackend::new(g, 2);
        let mut out = vec![1; g.payload_bytes];
        b.read_sector(0, &mut out).unwrap();
        assert!(out.iter().all(|byte| *byte == 0));
        b.raw_sector_mut(1).unwrap()[100] = 1;
        assert!(matches!(
            b.read_sector(1, &mut out),
            Err(SectorError::BadMagic { lba: 1 })
        ));
    }

    #[test]
    fn run_codec_round_trip() {
        let g = Geometry::for_sector_size(528).unwrap();
        let payload: Vec<u8> = (0..512 * 8).map(|i| (i * 7) as u8).collect();
        let mut raw = vec![0; 528 * 8];
        g.encode_run(100, &payload, &mut raw).unwrap();
        let mut back = vec![0; 512 * 8];
        g.decode_run(100, &raw, &mut back).unwrap();
        assert_eq!(back, payload);
        assert!(g.decode_run(101, &raw, &mut back).is_err());
    }
}
