// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Clusters: one info byte, then a (possibly compressed) payload holding an offset
//! table followed by the blobs.

use std::io::{self, BufReader, Read};

use crate::codec::{INPUT_BUFFER, with_decoder};
use crate::source::{Source, SourceReader};
use crate::{Error, Result};

/// Bit 4 of the info byte: offsets are 8 bytes instead of 4.
pub const EXTENDED_FLAG: u8 = 0x10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Compression {
    None,
    /// Obsolete; libzim rejects it too.
    Zlib,
    /// Obsolete; libzim rejects it too.
    Bzip2,
    /// LZMA2 in an XZ container (ZIMs from before ~2021).
    Xz,
    Zstd,
}

impl Compression {
    pub fn from_info_byte(info: u8) -> Result<Self> {
        Ok(match info & 0x0f {
            0 | 1 => Self::None,
            2 => Self::Zlib,
            3 => Self::Bzip2,
            4 => Self::Xz,
            5 => Self::Zstd,
            other => return Err(Error::UnsupportedCompression(other)),
        })
    }

    pub fn code(self) -> u8 {
        match self {
            Self::None => 1,
            Self::Zlib => 2,
            Self::Bzip2 => 3,
            Self::Xz => 4,
            Self::Zstd => 5,
        }
    }

    pub fn is_compressed(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Debug)]
enum Payload {
    /// Decompressed bytes (offset table + blobs).
    Owned(Vec<u8>),
    /// Uncompressed cluster: blobs are read straight from the source at `base + offset`.
    Direct { base: u64 },
}

/// A decoded cluster: its offset table and, for compressed clusters, the payload.
#[derive(Debug)]
pub struct ClusterData {
    index: u32,
    compression: Compression,
    extended: bool,
    /// `blob_count + 1` offsets relative to the payload start.
    offsets: Vec<u64>,
    payload: Payload,
}

impl ClusterData {
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn compression(&self) -> Compression {
        self.compression
    }

    pub fn is_extended(&self) -> bool {
        self.extended
    }

    /// Uncompressed clusters are served directly from the source, not from memory.
    pub fn is_direct(&self) -> bool {
        matches!(self.payload, Payload::Direct { .. })
    }

    pub fn blob_count(&self) -> u32 {
        (self.offsets.len() - 1) as u32
    }

    /// `(start, end)` of a blob relative to the payload start.
    pub fn blob_range(&self, blob: u32) -> Option<(u64, u64)> {
        let i = blob as usize;
        (i + 1 < self.offsets.len()).then(|| (self.offsets[i], self.offsets[i + 1]))
    }

    pub fn blob_size(&self, blob: u32) -> Option<u64> {
        self.blob_range(blob).map(|(s, e)| e - s)
    }

    /// Total payload size in bytes (decompressed).
    pub fn payload_len(&self) -> u64 {
        self.offsets.last().copied().unwrap_or(0)
    }

    pub(crate) fn owned_bytes(&self) -> Option<&[u8]> {
        match &self.payload {
            Payload::Owned(v) => Some(v),
            Payload::Direct { .. } => None,
        }
    }

    pub(crate) fn direct_base(&self) -> Option<u64> {
        match &self.payload {
            Payload::Direct { base } => Some(*base),
            Payload::Owned(_) => None,
        }
    }

    /// Approximate heap usage, for cache accounting.
    pub fn memory_footprint(&self) -> usize {
        self.offsets.len() * 8 + self.owned_bytes().map_or(0, <[u8]>::len)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ClusterReadConfig {
    /// Refuse to decompress beyond this many bytes.
    pub max_decompressed: u64,
    /// Upper bound on blobs per cluster (libzim uses the entry count).
    pub max_blobs: u64,
}

fn read_le(bytes: &[u8], at: usize, width: usize) -> u64 {
    let mut v = 0u64;
    for (i, b) in bytes[at..at + width].iter().enumerate() {
        v |= u64::from(*b) << (8 * i);
    }
    v
}

/// Size in bytes of the offset table, given its first entry (the offset of the first
/// blob), after the sanity checks that only need that entry.
fn table_len(first: u64, width: usize, max_blobs: u64) -> Result<usize> {
    let w = width as u64;
    if first != w && first < 2 * w {
        return Err(Error::corrupt(
            "offset of first blob in cluster is too small",
        ));
    }
    if !first.is_multiple_of(w) {
        return Err(Error::corrupt(
            "offset of first blob in cluster is misaligned",
        ));
    }
    if first / w > max_blobs.saturating_add(1) {
        return Err(Error::corrupt(
            "cluster claims more blobs than the archive has entries",
        ));
    }
    usize::try_from(first).map_err(|_| Error::corrupt("cluster offset table is too large"))
}

/// Parse and validate the offset table at the start of a payload. `payload_len`, when
/// known, bounds every offset.
fn parse_offsets(
    bytes: &[u8],
    width: usize,
    max_blobs: u64,
    payload_len: Option<u64>,
) -> Result<Vec<u64>> {
    if bytes.len() < width {
        return Err(Error::corrupt("cluster is too short for an offset table"));
    }
    let first = read_le(bytes, 0, width);
    let table = table_len(first, width, max_blobs)?;
    if table > bytes.len() {
        return Err(Error::corrupt(
            "offset of first blob in cluster is beyond the cluster",
        ));
    }
    let count = table / width;
    let mut offsets = Vec::with_capacity(count);
    let mut prev = 0u64;
    for i in 0..count {
        let v = read_le(bytes, i * width, width);
        if v < prev {
            return Err(Error::corrupt("blob offsets in cluster are not ordered"));
        }
        if let Some(len) = payload_len
            && v > len
        {
            return Err(Error::corrupt("blob offset points beyond the cluster"));
        }
        offsets.push(v);
        prev = v;
    }
    Ok(offsets)
}

pub(crate) fn read_cluster(
    source: &dyn Source,
    index: u32,
    offset: u64,
    cfg: &ClusterReadConfig,
) -> Result<ClusterData> {
    let info = source.slice(offset, 1)?[0];
    let compression = Compression::from_info_byte(info)?;
    let extended = info & EXTENDED_FLAG != 0;
    let width: usize = if extended { 8 } else { 4 };
    let payload_start = offset + 1;
    if compression.is_compressed() {
        let run = |r: &mut dyn Read| read_payload(r, width, cfg);
        let (data, offsets) = match source.contiguous_tail(payload_start) {
            Some(tail) => with_decoder(compression, tail, run)?,
            None => with_decoder(compression, buffered(source, payload_start), run)?,
        };
        Ok(ClusterData {
            index,
            compression,
            extended,
            offsets,
            payload: Payload::Owned(data),
        })
    } else {
        let remaining = source.len().saturating_sub(payload_start);
        let head = source.slice(payload_start, width.min(remaining as usize))?;
        if head.len() < width {
            return Err(Error::corrupt("cluster is too short for an offset table"));
        }
        let first = read_le(&head, 0, width);
        let w = width as u64;
        if !first.is_multiple_of(w) || first == 0 || first / w * w > remaining {
            return Err(Error::corrupt("offset of first blob in cluster is invalid"));
        }
        let table = source.slice(payload_start, (first / w * w) as usize)?;
        let offsets = parse_offsets(&table, width, cfg.max_blobs, Some(remaining))?;
        Ok(ClusterData {
            index,
            compression,
            extended,
            offsets,
            payload: Payload::Direct {
                base: payload_start,
            },
        })
    }
}

/// Outcome of [`read_cluster_blob`].
#[derive(Debug)]
pub(crate) enum StreamedBlob {
    /// Decoding stopped at the end of the requested blob; nothing else was kept.
    Blob(Vec<u8>),
    /// The blob sits late in the cluster, so stopping early would have saved little: the
    /// whole cluster was decoded and can be cached.
    Cluster(ClusterData),
}

/// Outcome of [`read_cluster_blob_size`].
#[derive(Debug)]
pub(crate) enum StreamedSize {
    /// Only the compressed cluster's offset table was decoded.
    Size(u64),
    /// An uncompressed cluster's offset table was read directly and can be cached.
    Cluster(ClusterData),
}

fn read_offset_table(
    r: &mut dyn Read,
    width: usize,
    cfg: &ClusterReadConfig,
) -> Result<(Vec<u8>, Vec<u64>)> {
    let mut data = Vec::with_capacity(width);
    Read::take(&mut *r, width as u64)
        .read_to_end(&mut data)
        .map_err(|e| Error::Decode(e.to_string()))?;
    if data.len() < width {
        return Err(Error::corrupt("cluster is too short for an offset table"));
    }
    let table_size = table_len(read_le(&data, 0, width), width, cfg.max_blobs)?;
    if table_size as u64 > cfg.max_decompressed {
        return Err(Error::ClusterTooLarge {
            size: table_size as u64,
            limit: cfg.max_decompressed,
        });
    }
    // The table size is only a claim until the data is there, so cap the initial
    // reservation and let the buffer grow with what the decoder actually produces.
    data.reserve(table_size.min(64 << 10).saturating_sub(data.len()));
    Read::take(&mut *r, (table_size - width) as u64)
        .read_to_end(&mut data)
        .map_err(|e| Error::Decode(e.to_string()))?;
    if data.len() != table_size {
        return Err(Error::corrupt("cluster ends before the requested blob"));
    }
    let offsets = parse_offsets(&data, width, cfg.max_blobs, None)?;
    Ok((data, offsets))
}

/// Most bytes reserved up front on the strength of an offset table alone, which is only a
/// claim until the decoder has produced the data it describes. Honest clusters (a few
/// MiB) get their buffer exactly sized; a corrupt one can waste at most this much.
const MAX_TRUSTED_PREALLOC: u64 = 64 << 20;

/// A reader over the source from `start`, buffered for the decoders (a contiguous source
/// hands its mapped bytes to them directly and needs no buffer).
fn buffered(source: &dyn Source, start: u64) -> BufReader<SourceReader<'_>> {
    BufReader::with_capacity(INPUT_BUFFER, SourceReader::new(source, start))
}

fn too_large(size: u64, cfg: &ClusterReadConfig) -> Error {
    Error::ClusterTooLarge {
        size,
        limit: cfg.max_decompressed,
    }
}

/// How many of `want` bytes to reserve up front: all of them, within what
/// [`MAX_TRUSTED_PREALLOC`] allows.
fn trusted_len(want: u64) -> usize {
    usize::try_from(want.min(MAX_TRUSTED_PREALLOC)).unwrap_or(0)
}

/// Read the rest of a payload whose offset table is in `data` and whose end is at
/// `total`: the buffer is sized once, so there is no doubling and copying and no slack
/// the cache budget would not see.
fn read_rest(
    r: &mut dyn Read,
    data: &mut Vec<u8>,
    total: u64,
    cfg: &ClusterReadConfig,
) -> Result<()> {
    let want = total.min(cfg.max_decompressed);
    data.reserve_exact(trusted_len(want).saturating_sub(data.len()));
    let room = cfg
        .max_decompressed
        .saturating_add(1)
        .saturating_sub(data.len() as u64);
    Read::take(&mut *r, room)
        .read_to_end(data)
        .map_err(|e| Error::Decode(e.to_string()))?;
    if data.len() as u64 > cfg.max_decompressed {
        return Err(too_large(data.len() as u64, cfg));
    }
    if total > data.len() as u64 {
        return Err(Error::corrupt("blob offset points beyond the cluster"));
    }
    data.shrink_to_fit();
    Ok(())
}

/// Read and drop up to `n` bytes, in big enough steps that the decoder is called few times.
fn skip_bytes(r: &mut dyn Read, mut n: u64) -> Result<u64> {
    let mut scratch = vec![0u8; (64 << 10).min(usize::try_from(n).unwrap_or(usize::MAX))];
    let mut skipped = 0;
    while n > 0 {
        let step = scratch.len().min(usize::try_from(n).unwrap_or(usize::MAX));
        match r.read(&mut scratch[..step]) {
            Ok(0) => break,
            Ok(got) => {
                skipped += got as u64;
                n -= got as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::Decode(e.to_string())),
        }
    }
    Ok(skipped)
}

/// Decode a whole compressed payload: the offset table, then the blobs.
fn read_payload(
    r: &mut dyn Read,
    width: usize,
    cfg: &ClusterReadConfig,
) -> Result<(Vec<u8>, Vec<u64>)> {
    let (mut data, offsets) = read_offset_table(r, width, cfg)?;
    let total = offsets[offsets.len() - 1];
    read_rest(r, &mut data, total, cfg)?;
    Ok((data, offsets))
}

/// Read the byte length of one blob without decompressing any blobs in the cluster.
pub(crate) fn read_cluster_blob_size(
    source: &dyn Source,
    index: u32,
    offset: u64,
    blob: u32,
    cfg: &ClusterReadConfig,
) -> Result<StreamedSize> {
    let info = source.slice(offset, 1)?[0];
    let compression = Compression::from_info_byte(info)?;
    if !compression.is_compressed() {
        return read_cluster(source, index, offset, cfg).map(StreamedSize::Cluster);
    }
    let extended = info & EXTENDED_FLAG != 0;
    let width: usize = if extended { 8 } else { 4 };
    let payload_start = offset + 1;
    let run = |r: &mut dyn Read| -> Result<StreamedSize> {
        let (_data, offsets) = read_offset_table(r, width, cfg)?;
        let (start, end) = offsets
            .get(blob as usize)
            .zip(offsets.get(blob as usize + 1))
            .map(|(s, e)| (*s, *e))
            .ok_or_else(|| {
                Error::corrupt(format!("blob {blob} does not exist in cluster {index}"))
            })?;
        let total = offsets[offsets.len() - 1];
        if total > cfg.max_decompressed {
            return Err(Error::ClusterTooLarge {
                size: total,
                limit: cfg.max_decompressed,
            });
        }
        Ok(StreamedSize::Size(end - start))
    };
    match source.contiguous_tail(payload_start) {
        Some(tail) => with_decoder(compression, tail, run),
        None => with_decoder(compression, buffered(source, payload_start), run),
    }
}

/// Read one blob of a compressed cluster without decoding the rest of it.
///
/// The decoder is stopped at the end of the blob, which is on average half way through
/// the cluster. When the blob ends in the second half of the payload (known from the
/// offset table) the remainder is decoded as well and the whole cluster is returned
/// instead, so that the caller can cache it. Uncompressed clusters go through
/// [`read_cluster`] and come back as [`StreamedBlob::Cluster`].
///
/// A blob that is truncated, or an offset table that disagrees with the payload, is
/// reported as corruption just like in [`read_cluster`], except that blobs and offsets
/// after the requested one are never looked at.
pub(crate) fn read_cluster_blob(
    source: &dyn Source,
    index: u32,
    offset: u64,
    blob: u32,
    cfg: &ClusterReadConfig,
) -> Result<StreamedBlob> {
    let info = source.slice(offset, 1)?[0];
    let compression = Compression::from_info_byte(info)?;
    if !compression.is_compressed() {
        return read_cluster(source, index, offset, cfg).map(StreamedBlob::Cluster);
    }
    let extended = info & EXTENDED_FLAG != 0;
    let width: usize = if extended { 8 } else { 4 };
    let payload_start = offset + 1;
    let run = |r: &mut dyn Read| -> Result<StreamedBlob> {
        let (mut data, offsets) = read_offset_table(r, width, cfg)?;
        let table_size = data.len();

        let (start, end) = offsets
            .get(blob as usize)
            .zip(offsets.get(blob as usize + 1))
            .map(|(s, e)| (*s, *e))
            .ok_or_else(|| {
                Error::corrupt(format!("blob {blob} does not exist in cluster {index}"))
            })?;
        let total = offsets[offsets.len() - 1];
        if total > cfg.max_decompressed {
            return Err(too_large(total, cfg));
        }

        if end.saturating_mul(2) > total {
            // Late in the cluster: finish the job and keep everything.
            read_rest(r, &mut data, total, cfg)?;
            return Ok(StreamedBlob::Cluster(ClusterData {
                index,
                compression,
                extended,
                offsets,
                payload: Payload::Owned(data),
            }));
        }

        let skip = start - table_size as u64;
        if skip > 0 && skip_bytes(r, skip)? != skip {
            return Err(Error::corrupt("cluster ends before the requested blob"));
        }
        let want = end - start;
        let mut out = Vec::with_capacity(trusted_len(want));
        Read::take(&mut *r, want)
            .read_to_end(&mut out)
            .map_err(|e| Error::Decode(e.to_string()))?;
        if out.len() as u64 != want {
            return Err(Error::corrupt("cluster ends before the requested blob"));
        }
        Ok(StreamedBlob::Blob(out))
    };
    match source.contiguous_tail(payload_start) {
        Some(tail) => with_decoder(compression, tail, run),
        None => with_decoder(compression, buffered(source, payload_start), run),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::MemorySource;

    fn cfg() -> ClusterReadConfig {
        ClusterReadConfig {
            max_decompressed: 1 << 20,
            max_blobs: 100,
        }
    }

    #[test]
    fn uncompressed_cluster() {
        // info byte 1, offsets [12, 25, 29], then "<h1>Auto</h1>" and "Auto".
        let mut c = vec![1u8];
        for o in [12u32, 25, 29] {
            c.extend_from_slice(&o.to_le_bytes());
        }
        c.extend_from_slice(b"<h1>Auto</h1>Auto");
        let src = MemorySource::new(c);
        let d = read_cluster(&src, 0, 0, &cfg()).unwrap();
        assert!(d.is_direct());
        assert_eq!(d.blob_count(), 2);
        assert_eq!(d.blob_range(0), Some((12, 25)));
        assert_eq!(d.blob_range(1), Some((25, 29)));
        assert_eq!(d.blob_range(2), None);
        assert_eq!(d.compression(), Compression::None);
    }

    #[test]
    fn rejects_bad_offsets() {
        let mk = |offs: &[u32]| {
            let mut c = vec![1u8];
            for o in offs {
                c.extend_from_slice(&o.to_le_bytes());
            }
            c.extend_from_slice(&[0u8; 64]);
            MemorySource::new(c)
        };
        assert!(
            read_cluster(&mk(&[0]), 0, 0, &cfg()).is_err(),
            "zero first offset"
        );
        assert!(
            read_cluster(&mk(&[6, 10]), 0, 0, &cfg()).is_err(),
            "misaligned"
        );
        assert!(
            read_cluster(&mk(&[12, 8, 20]), 0, 0, &cfg()).is_err(),
            "unordered"
        );
        assert!(
            read_cluster(&mk(&[4]), 0, 0, &cfg()).is_ok(),
            "zero blobs is legal"
        );
        assert!(
            read_cluster(&mk(&[4000]), 0, 0, &cfg()).is_err(),
            "table beyond cluster"
        );
        let mut c = vec![2u8];
        c.extend_from_slice(&[0u8; 16]);
        assert!(matches!(
            read_cluster(&MemorySource::new(c), 0, 0, &cfg()),
            Err(Error::UnsupportedCompression(2))
        ));
    }

    #[cfg(feature = "zstd-c")]
    #[test]
    fn zstd_cluster_roundtrip() {
        let mut payload = Vec::new();
        for o in [12u32, 17, 20] {
            payload.extend_from_slice(&o.to_le_bytes());
        }
        payload.extend_from_slice(b"helloabc");
        let compressed = zstd::bulk::compress(&payload, 3).unwrap();
        let mut c = vec![5u8];
        c.extend_from_slice(&compressed);
        c.extend_from_slice(b"trailing bytes of the next cluster");
        let src = MemorySource::new(c);
        let d = read_cluster(&src, 3, 0, &cfg()).unwrap();
        assert!(!d.is_direct());
        assert_eq!(d.blob_count(), 2);
        assert_eq!(&d.owned_bytes().unwrap()[12..17], b"hello");
        assert_eq!(d.payload_len(), 20);
        let small = ClusterReadConfig {
            max_decompressed: 10,
            max_blobs: 100,
        };
        assert!(matches!(
            read_cluster(&src, 3, 0, &small),
            Err(Error::ClusterTooLarge { .. })
        ));
    }
}

#[cfg(test)]
mod more_tests {
    use super::*;
    use crate::source::MemorySource;

    fn cfg() -> ClusterReadConfig {
        ClusterReadConfig {
            max_decompressed: 1 << 20,
            max_blobs: 100,
        }
    }

    #[test]
    fn info_byte_codes() {
        assert_eq!(Compression::from_info_byte(0).unwrap(), Compression::None);
        assert_eq!(Compression::from_info_byte(1).unwrap(), Compression::None);
        assert_eq!(Compression::from_info_byte(2).unwrap(), Compression::Zlib);
        assert_eq!(Compression::from_info_byte(3).unwrap(), Compression::Bzip2);
        assert_eq!(Compression::from_info_byte(4).unwrap(), Compression::Xz);
        assert_eq!(Compression::from_info_byte(5).unwrap(), Compression::Zstd);
        assert_eq!(
            Compression::from_info_byte(0x15).unwrap(),
            Compression::Zstd,
            "extended flag is separate"
        );
        for code in 6..=15u8 {
            assert!(
                matches!(Compression::from_info_byte(code), Err(Error::UnsupportedCompression(c)) if c == code)
            );
        }
        for c in [
            Compression::None,
            Compression::Zlib,
            Compression::Bzip2,
            Compression::Xz,
            Compression::Zstd,
        ] {
            assert_eq!(Compression::from_info_byte(c.code()).unwrap(), c);
            assert_eq!(c.is_compressed(), c != Compression::None);
        }
    }

    #[test]
    fn extended_uncompressed_cluster() {
        let mut c = vec![1u8 | EXTENDED_FLAG];
        for o in [24u64, 27, 30] {
            c.extend_from_slice(&o.to_le_bytes());
        }
        c.extend_from_slice(b"abcdef");
        let src = MemorySource::new(c);
        let d = read_cluster(&src, 4, 0, &cfg()).unwrap();
        assert!(d.is_extended() && d.is_direct());
        assert_eq!(d.index(), 4);
        assert_eq!(d.blob_count(), 2);
        assert_eq!(d.blob_range(1), Some((27, 30)));
        assert_eq!(d.blob_size(0), Some(3));
        assert_eq!(d.blob_size(2), None);
        assert_eq!(d.payload_len(), 30);
        assert_eq!(d.memory_footprint(), 3 * 8);
        assert!(d.owned_bytes().is_none());
        assert_eq!(d.direct_base(), Some(1));
    }

    #[test]
    fn blob_count_is_bounded_by_the_archive() {
        let mut c = vec![1u8];
        for o in [16u32, 16, 16, 16] {
            c.extend_from_slice(&o.to_le_bytes());
        }
        let src = MemorySource::new(c);
        assert!(read_cluster(&src, 0, 0, &cfg()).is_ok());
        let tight = ClusterReadConfig {
            max_decompressed: 1 << 20,
            max_blobs: 2,
        };
        assert!(matches!(
            read_cluster(&src, 0, 0, &tight),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn uncompressed_table_beyond_the_file() {
        let mut c = vec![1u8];
        c.extend_from_slice(&40u32.to_le_bytes());
        c.extend_from_slice(&[0; 8]);
        let src = MemorySource::new(c);
        assert!(matches!(
            read_cluster(&src, 0, 0, &cfg()),
            Err(Error::Corrupt(_))
        ));
        let src = MemorySource::new(vec![1u8, 4]);
        assert!(
            matches!(read_cluster(&src, 0, 0, &cfg()), Err(Error::Corrupt(_))),
            "short table"
        );
        let src = MemorySource::new(vec![1u8]);
        assert!(read_cluster(&src, 0, 0, &cfg()).is_err(), "no table at all");
        assert!(
            matches!(
                read_cluster(&src, 0, 5, &cfg()),
                Err(Error::OutOfBounds { .. })
            ),
            "info byte beyond file"
        );
    }

    #[test]
    fn parse_offsets_rules() {
        let tbl = |offs: &[u32]| {
            offs.iter()
                .flat_map(|o| o.to_le_bytes())
                .collect::<Vec<u8>>()
        };
        assert_eq!(parse_offsets(&tbl(&[4]), 4, 10, Some(4)).unwrap(), vec![4]);
        assert_eq!(
            parse_offsets(&tbl(&[8, 8]), 4, 10, Some(8)).unwrap(),
            vec![8, 8],
            "zero-length blob"
        );
        assert!(
            parse_offsets(&tbl(&[8, 9]), 4, 10, Some(8)).is_err(),
            "beyond payload"
        );
        assert!(
            parse_offsets(&tbl(&[8, 9]), 4, 10, None).is_ok(),
            "unbounded when payload length unknown"
        );
        assert!(
            parse_offsets(&tbl(&[12, 8, 20]), 4, 10, None).is_err(),
            "unordered"
        );
        assert!(
            parse_offsets(&tbl(&[5, 8]), 4, 10, None).is_err(),
            "misaligned"
        );
        assert!(parse_offsets(&tbl(&[0]), 4, 10, None).is_err(), "zero");
        assert!(parse_offsets(&[1, 2], 4, 10, None).is_err(), "too short");
    }

    /// A zstd cluster of `n` blobs of 100 bytes each, followed by unrelated bytes.
    #[cfg(feature = "zstd-c")]
    fn zstd_blobs(n: u32) -> (MemorySource, Vec<Vec<u8>>) {
        let blobs: Vec<Vec<u8>> = (0..n)
            .map(|i| format!("{i:04}").repeat(25).into_bytes())
            .collect();
        let first = 4 * (n + 1);
        let mut payload = Vec::new();
        let mut at = first;
        payload.extend_from_slice(&at.to_le_bytes());
        for b in &blobs {
            at += b.len() as u32;
            payload.extend_from_slice(&at.to_le_bytes());
        }
        for b in &blobs {
            payload.extend_from_slice(b);
        }
        let mut c = vec![5u8];
        c.extend_from_slice(&zstd::bulk::compress(&payload, 3).unwrap());
        c.extend_from_slice(b"the next cluster");
        (MemorySource::new(c), blobs)
    }

    #[cfg(feature = "zstd-c")]
    #[test]
    fn streaming_stops_early_for_early_blobs_and_keeps_late_clusters() {
        let (src, blobs) = zstd_blobs(20);
        for (i, want) in blobs.iter().enumerate() {
            match read_cluster_blob(&src, 9, 0, i as u32, &cfg()).unwrap() {
                StreamedBlob::Blob(got) => {
                    assert!(i < 9, "blob {i} ends in the first half");
                    assert_eq!(&got, want, "blob {i}");
                }
                StreamedBlob::Cluster(c) => {
                    assert!(i >= 9, "blob {i} ends in the second half");
                    let (s, e) = c.blob_range(i as u32).unwrap();
                    assert_eq!(&c.owned_bytes().unwrap()[s as usize..e as usize], want);
                    assert_eq!(c.index(), 9);
                    assert_eq!(c.blob_count(), 20);
                }
            }
        }
    }

    /// A source that is not contiguous in memory (so decoders stream from it) and counts
    /// the bytes handed out.
    #[cfg(feature = "zstd-c")]
    struct CountingSource {
        inner: MemorySource,
        read: std::sync::atomic::AtomicU64,
    }

    #[cfg(feature = "zstd-c")]
    impl Source for CountingSource {
        fn len(&self) -> u64 {
            self.inner.len()
        }

        fn slice(&self, offset: u64, len: usize) -> Result<std::borrow::Cow<'_, [u8]>> {
            self.read
                .fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
            self.inner.slice(offset, len)
        }

        fn contiguous_tail(&self, _offset: u64) -> Option<&[u8]> {
            None
        }

        fn describe(&self) -> String {
            "counting".into()
        }
    }

    /// The point of streaming: reading an early blob must not pull the whole compressed
    /// cluster through the decoder.
    #[cfg(feature = "zstd-c")]
    #[test]
    fn streaming_an_early_blob_reads_a_fraction_of_the_cluster() {
        // 4 MiB of incompressible bytes in 64 blobs of 64 KiB: compressed size ~ raw size.
        let n = 64u32;
        let blob_len = 64 * 1024u32;
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut noise = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let first = 4 * (n + 1);
        let mut payload = Vec::new();
        for i in 0..=n {
            payload.extend_from_slice(&(first + i * blob_len).to_le_bytes());
        }
        let data: Vec<u8> = (0..(n * blob_len) as usize / 8)
            .flat_map(|_| noise().to_le_bytes())
            .collect();
        payload.extend_from_slice(&data);
        let mut c = vec![5u8];
        c.extend_from_slice(&zstd::bulk::compress(&payload, 1).unwrap());
        let compressed = c.len() as u64;
        let src = CountingSource {
            inner: MemorySource::new(c),
            read: std::sync::atomic::AtomicU64::new(0),
        };
        let big = ClusterReadConfig {
            max_decompressed: 1 << 30,
            max_blobs: 1000,
        };
        let read = || src.read.swap(0, std::sync::atomic::Ordering::Relaxed);

        let StreamedBlob::Blob(got) = read_cluster_blob(&src, 0, 0, 2, &big).unwrap() else {
            panic!("blob 2 of 64 is in the first half");
        };
        assert_eq!(got, data[2 * blob_len as usize..3 * blob_len as usize]);
        let early = read();
        assert!(
            early < compressed / 4,
            "early blob read {early} of {compressed} compressed bytes"
        );

        // the full path has to read everything, which is what the early path saves
        read_cluster(&src, 0, 0, &big).unwrap();
        let full = read();
        assert!(
            full >= compressed - 1,
            "full decode read {full} of {compressed}"
        );

        // a late blob finishes the job and returns the cluster
        let StreamedBlob::Cluster(cluster) = read_cluster_blob(&src, 0, 0, 60, &big).unwrap()
        else {
            panic!("blob 60 of 64 is in the second half");
        };
        assert_eq!(cluster.blob_count(), n);
        assert!(read() >= compressed - 1);

        // blob_size reads only the offset table, even for the last blob
        let StreamedSize::Size(sz) = read_cluster_blob_size(&src, 0, 0, 63, &big).unwrap() else {
            panic!("compressed cluster should return Size");
        };
        assert_eq!(sz, u64::from(blob_len));
        let size_read = read();
        assert!(
            size_read < compressed / 8,
            "blob_size read {size_read} of {compressed} compressed bytes"
        );
    }

    #[cfg(feature = "zstd-c")]
    #[test]
    fn streaming_handles_unbounded_max_decompressed_and_truncated_frames() {
        let (src, blobs) = zstd_blobs(4);
        let max_cfg = ClusterReadConfig {
            max_decompressed: u64::MAX,
            max_blobs: 100,
        };
        // late blob must not overflow `max_decompressed + 1`
        let StreamedBlob::Cluster(c) = read_cluster_blob(&src, 0, 0, 3, &max_cfg).unwrap() else {
            panic!("last blob is in the second half");
        };
        let (s, e) = c.blob_range(3).unwrap();
        assert_eq!(&c.owned_bytes().unwrap()[s as usize..e as usize], &blobs[3]);

        // a compressed frame truncated mid-stream is a Decode error across both paths
        let raw = src.slice(0, src.len() as usize).unwrap().into_owned();
        let truncated = MemorySource::new(raw[..raw.len() - 25].to_vec());
        assert!(matches!(
            read_cluster(&truncated, 0, 0, &cfg()),
            Err(Error::Decode(_))
        ));
        assert!(matches!(
            read_cluster_blob(&truncated, 0, 0, 3, &cfg()),
            Err(Error::Decode(_))
        ));
    }

    /// Pre-compressed clusters of 4×32-byte blobs (`a*32`, `b*32`, `c*32`, `d*32`) followed
    /// by trailing bytes, so early-stop streaming and `blob_size` are also exercised under
    /// the pure-Rust codec backends (`zstd-pure`, `xz-pure`).
    #[cfg(any(feature = "zstd-c", feature = "zstd-pure"))]
    #[test]
    fn streaming_zstd_works_with_any_zstd_backend() {
        const ZSTD_CLUSTER: &[u8] = &[
            5, 40, 181, 47, 253, 32, 148, 5, 1, 0, 192, 20, 0, 0, 0, 52, 0, 0, 0, 84, 0, 0, 0, 116,
            0, 0, 0, 148, 0, 0, 0, 97, 98, 99, 100, 4, 20, 0, 28, 114, 236, 29, 116, 97, 105, 108,
        ];
        let src = MemorySource::new(ZSTD_CLUSTER.to_vec());
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 0, &cfg()).unwrap(),
            StreamedBlob::Blob(b) if b == vec![b'a'; 32]
        ));
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 3, &cfg()).unwrap(),
            StreamedBlob::Cluster(c) if c.blob_count() == 4
        ));
        assert!(matches!(
            read_cluster_blob_size(&src, 0, 0, 2, &cfg()).unwrap(),
            StreamedSize::Size(32)
        ));
    }

    #[cfg(any(feature = "xz-c", feature = "xz-pure"))]
    #[test]
    fn streaming_xz_works_with_any_xz_backend() {
        const XZ_CLUSTER: &[u8] = &[
            4, 253, 55, 122, 88, 90, 0, 0, 4, 230, 214, 180, 70, 2, 0, 33, 1, 22, 0, 0, 0, 116, 47,
            229, 163, 224, 0, 147, 0, 27, 93, 0, 10, 0, 51, 69, 89, 90, 58, 55, 15, 47, 68, 23,
            202, 176, 124, 18, 56, 201, 244, 142, 255, 78, 101, 246, 77, 113, 0, 0, 0, 242, 14, 47,
            47, 203, 213, 94, 45, 0, 1, 55, 148, 1, 0, 0, 0, 125, 5, 16, 70, 177, 196, 103, 251, 2,
            0, 0, 0, 0, 4, 89, 90, 116, 97, 105, 108,
        ];
        let src = MemorySource::new(XZ_CLUSTER.to_vec());
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 0, &cfg()).unwrap(),
            StreamedBlob::Blob(b) if b == vec![b'a'; 32]
        ));
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 3, &cfg()).unwrap(),
            StreamedBlob::Cluster(c) if c.blob_count() == 4
        ));
        assert!(matches!(
            read_cluster_blob_size(&src, 0, 0, 2, &cfg()).unwrap(),
            StreamedSize::Size(32)
        ));
    }

    #[cfg(feature = "zstd-c")]
    #[test]
    fn streaming_reports_bad_requests_and_bad_data() {
        let (src, _) = zstd_blobs(4);
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 4, &cfg()),
            Err(Error::Corrupt(m)) if m.contains("does not exist")
        ));
        let small = ClusterReadConfig {
            max_decompressed: 100,
            max_blobs: 100,
        };
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 0, &small),
            Err(Error::ClusterTooLarge { .. })
        ));
        let few = ClusterReadConfig {
            max_decompressed: 1 << 20,
            max_blobs: 2,
        };
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 0, &few),
            Err(Error::Corrupt(_))
        ));

        // the table promises more bytes than the payload holds
        let mut payload = Vec::new();
        for o in [12u32, 20, 5000] {
            payload.extend_from_slice(&o.to_le_bytes());
        }
        payload.extend_from_slice(b"12345678");
        let mut c = vec![5u8];
        c.extend_from_slice(&zstd::bulk::compress(&payload, 1).unwrap());
        let src = MemorySource::new(c);
        assert!(
            matches!(
                read_cluster_blob(&src, 0, 0, 0, &cfg()),
                Ok(StreamedBlob::Blob(b)) if b == b"12345678"
            ),
            "the first blob is intact; the broken one is never looked at"
        );
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 1, &cfg()),
            Err(Error::Corrupt(_))
        ));

        let mut garbage = vec![5u8];
        garbage.extend_from_slice(b"this is not zstd");
        assert!(matches!(
            read_cluster_blob(&MemorySource::new(garbage), 0, 0, 0, &cfg()),
            Err(Error::Decode(_))
        ));
        assert!(matches!(
            read_cluster_blob(&MemorySource::new(vec![5u8]), 0, 0, 0, &cfg()),
            Err(Error::Decode(_) | Error::Corrupt(_))
        ));
    }

    #[test]
    fn streaming_uncompressed_clusters_are_returned_whole() {
        let mut c = vec![1u8];
        for o in [12u32, 15, 17] {
            c.extend_from_slice(&o.to_le_bytes());
        }
        c.extend_from_slice(b"abcde");
        let src = MemorySource::new(c);
        assert!(matches!(
            read_cluster_blob(&src, 0, 0, 1, &cfg()).unwrap(),
            StreamedBlob::Cluster(c) if c.is_direct()
        ));
    }

    #[cfg(feature = "zstd-c")]
    #[test]
    fn compressed_cluster_with_bad_table_is_rejected() {
        let mut payload = Vec::new();
        for o in [12u32, 100, 20] {
            payload.extend_from_slice(&o.to_le_bytes());
        }
        payload.extend_from_slice(b"12345678");
        let mut c = vec![5u8];
        c.extend_from_slice(&zstd::bulk::compress(&payload, 1).unwrap());
        assert!(matches!(
            read_cluster(&MemorySource::new(c), 0, 0, &cfg()),
            Err(Error::Corrupt(_))
        ));
        let mut garbage = vec![5u8];
        garbage.extend_from_slice(b"this is not zstd");
        assert!(matches!(
            read_cluster(&MemorySource::new(garbage), 0, 0, &cfg()),
            Err(Error::Decode(_))
        ));
    }
}
