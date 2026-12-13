// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Streaming cluster decompression. The ZIM format stores no compressed length, so a
//! decoder is handed "everything from the payload start to the end of the archive" and
//! stops at the end of the first frame/stream.

use std::io::{BufRead, Read};

use crate::cluster::Compression;
use crate::{Error, Result};

/// Largest zstd window accepted (matches libzstd's default `ZSTD_WINDOWLOG_LIMIT_DEFAULT`
/// of 2^27; some 5.0-era archives were written at level 22 and need exactly this).
#[cfg(feature = "zstd-pure")]
const ZSTD_MAX_WINDOW: u64 = 1 << 27;
/// Decoder memory allowed for one xz cluster. libzim wrote xz clusters with preset 9
/// (64 MiB dictionary); the limit stops a corrupt header from forcing a huge allocation.
#[cfg(any(feature = "xz-c", feature = "xz-pure"))]
const XZ_MEM_LIMIT: u64 = 128 << 20;

/// Input buffer for the readers that have to be wrapped in one: libzstd's recommended
/// input size, and a fair read size for the source underneath.
pub(crate) const INPUT_BUFFER: usize = 128 << 10;

/// Build the decoder for `compression` over `reader` and hand it to `f`. The decoder
/// stops at the end of the first frame/stream; `f` may stop reading sooner.
///
/// `reader` is buffered already (a slice of the mapped file is its own buffer), so the
/// native decoders read from it directly instead of copying through a buffer of their own.
pub(crate) fn with_decoder<T>(
    compression: Compression,
    reader: impl BufRead,
    f: impl FnOnce(&mut dyn Read) -> Result<T>,
) -> Result<T> {
    match compression {
        Compression::None => {
            let mut reader = reader;
            f(&mut reader)
        }
        // Cargo features are additive. Prefer the native backend when both are enabled.
        #[cfg(feature = "zstd-pure")]
        Compression::Zstd if !cfg!(feature = "zstd-c") => {
            let mut decoder = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(
                reader,
                ZSTD_MAX_WINDOW,
            )
            .map_err(|e| Error::Decode(e.to_string()))?;
            f(&mut decoder)
        }
        // A reused per-thread `DCtx` (`Decoder::with_context`) was measured and is not
        // faster here (4 KiB to 2 MiB clusters: within noise to 7 % slower), while it would
        // keep a window-sized buffer alive in every thread that ever decoded.
        #[cfg(feature = "zstd-c")]
        Compression::Zstd => {
            let decoder = zstd::stream::read::Decoder::with_buffer(reader)
                .map_err(|e| Error::Decode(e.to_string()))?;
            f(&mut decoder.single_frame())
        }
        #[cfg(feature = "xz-pure")]
        Compression::Xz if !cfg!(feature = "xz-c") => {
            let limit_kb = (XZ_MEM_LIMIT >> 10) as u32;
            f(&mut lzma_rust2::XzReader::new_mem_limit(
                reader, false, limit_kb,
            ))
        }
        #[cfg(feature = "xz-c")]
        Compression::Xz => {
            let stream = liblzma::stream::Stream::new_stream_decoder(XZ_MEM_LIMIT, 0)
                .map_err(|e| Error::Decode(e.to_string()))?;
            f(&mut liblzma::bufread::XzDecoder::new_stream(reader, stream))
        }
        other => Err(Error::UnsupportedCompression(other.code())),
    }
}

#[cfg(test)]
pub(crate) fn decode_to_vec(
    compression: Compression,
    reader: impl BufRead,
    limit: u64,
) -> Result<Vec<u8>> {
    with_decoder(compression, reader, |r| read_limited(r, limit))
}

#[cfg(test)]
fn read_limited(reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| Error::Decode(e.to_string()))?;
    if out.len() as u64 > limit {
        return Err(Error::ClusterTooLarge {
            size: out.len() as u64,
            limit,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passthrough_and_limits() {
        assert_eq!(
            decode_to_vec(Compression::None, &b"abc"[..], 3).unwrap(),
            b"abc"
        );
        assert!(matches!(
            decode_to_vec(Compression::None, &b"abcd"[..], 3),
            Err(Error::ClusterTooLarge { size: 4, limit: 3 })
        ));
        assert_eq!(
            decode_to_vec(Compression::None, &b""[..], 0).unwrap(),
            [] as [u8; 0]
        );
        assert!(matches!(
            decode_to_vec(Compression::Zlib, &b"x"[..], 10),
            Err(Error::UnsupportedCompression(2))
        ));
        assert!(matches!(
            decode_to_vec(Compression::Bzip2, &b"x"[..], 10),
            Err(Error::UnsupportedCompression(3))
        ));
    }

    #[cfg(any(feature = "zstd-c", feature = "zstd-pure"))]
    #[test]
    fn zstd_garbage_is_a_decode_error() {
        assert!(matches!(
            decode_to_vec(Compression::Zstd, &b"definitely not zstd"[..], 1000),
            Err(Error::Decode(_))
        ));
    }

    #[cfg(any(feature = "xz-c", feature = "xz-pure"))]
    #[test]
    fn xz_garbage_is_a_decode_error() {
        assert!(matches!(
            decode_to_vec(Compression::Xz, &b"definitely not xz"[..], 1000),
            Err(Error::Decode(_))
        ));
    }

    #[cfg(feature = "zstd-c")]
    #[test]
    fn zstd_stops_at_the_frame_end_and_honours_the_limit() {
        let data = b"hello hello hello".repeat(20);
        let mut input = zstd::bulk::compress(&data, 1).unwrap();
        input.extend_from_slice(b"garbage after the frame");
        assert_eq!(
            decode_to_vec(Compression::Zstd, &input[..], data.len() as u64).unwrap(),
            data
        );
        assert!(matches!(
            decode_to_vec(Compression::Zstd, &input[..], data.len() as u64 - 1),
            Err(Error::ClusterTooLarge { .. })
        ));
    }

    #[cfg(feature = "xz-c")]
    #[test]
    fn xz_roundtrip_with_trailing_bytes() {
        use std::io::Write;
        let data = b"xz xz xz".repeat(50);
        let mut enc = liblzma::write::XzEncoder::new(Vec::new(), 3);
        enc.write_all(&data).unwrap();
        let mut input = enc.finish().unwrap();
        input.extend_from_slice(b"next cluster");
        assert_eq!(
            decode_to_vec(Compression::Xz, &input[..], 1 << 20).unwrap(),
            data
        );
    }
}
