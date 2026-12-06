use std::cell::RefCell;
use std::io::{Read, Write};
use std::str::FromStr;

use thiserror::Error;

/// Compression algorithm used for payload entries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compression {
    /// Store payload entries without compression.
    None,
    /// Compress payload entries with gzip.
    Gzip,
    /// Compress payload entries with Brotli.
    Brotli,
    /// Compress payload entries with Zstandard.
    ///
    /// The packaged executable decompresses through Node's zlib Zstd
    /// bindings, so the target Node version must be 22.15 or newer.
    Zstd,
}

impl Compression {
    /// Return the original JavaScript enum index for fixture parity.
    ///
    /// # Example
    ///
    /// ```
    /// assert_eq!(pkg_rust::Compression::Brotli.as_index(), 2);
    /// assert_eq!(pkg_rust::Compression::Zstd.as_index(), 3);
    /// ```
    #[must_use]
    pub const fn as_index(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Gzip => 1,
            Self::Brotli => 2,
            Self::Zstd => 3,
        }
    }

    /// Return the original JavaScript enum label.
    ///
    /// # Example
    ///
    /// ```
    /// assert_eq!(pkg_rust::Compression::Gzip.cli_label(), "GZip");
    /// ```
    #[must_use]
    pub const fn cli_label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Gzip => "GZip",
            Self::Brotli => "Brotli",
            Self::Zstd => "Zstd",
        }
    }
}

impl Compression {
    /// Return the level used when no `--compress-level` is given.
    ///
    /// These match the historical encoder settings (flate2's default 6,
    /// Brotli quality 11, Zstd 3).
    ///
    /// # Example
    ///
    /// ```
    /// assert_eq!(pkg_rust::Compression::Zstd.default_level(), Some(3));
    /// assert_eq!(pkg_rust::Compression::None.default_level(), None);
    /// ```
    #[must_use]
    pub const fn default_level(self) -> Option<u32> {
        match self {
            Self::None => None,
            Self::Gzip => Some(6),
            Self::Brotli => Some(11),
            Self::Zstd => Some(3),
        }
    }

    /// Return the inclusive range of levels accepted for this algorithm.
    ///
    /// Every level in range decodes with the target Node's zlib defaults:
    /// Zstd stripes pledge their size, so even level 22 never needs a window
    /// above Node's default `windowLogMax` (27), and Brotli keeps a 4 MiB
    /// window.
    ///
    /// # Example
    ///
    /// ```
    /// assert_eq!(pkg_rust::Compression::Gzip.level_range(), Some((1, 9)));
    /// assert_eq!(pkg_rust::Compression::Brotli.level_range(), Some((0, 11)));
    /// assert_eq!(pkg_rust::Compression::Zstd.level_range(), Some((1, 22)));
    /// assert_eq!(pkg_rust::Compression::None.level_range(), None);
    /// ```
    #[must_use]
    pub const fn level_range(self) -> Option<(u32, u32)> {
        match self {
            Self::None => None,
            Self::Gzip => Some((1, 9)),
            Self::Brotli => Some((0, 11)),
            Self::Zstd => Some((1, 22)),
        }
    }

    /// Validate an optional explicit level and return the effective one.
    ///
    /// # Errors
    ///
    /// Returns [`CompressionLevelError`] when a level is given without a
    /// compression algorithm or is outside [`Compression::level_range`].
    ///
    /// # Example
    ///
    /// ```
    /// use pkg_rust::Compression;
    ///
    /// assert_eq!(Compression::Zstd.resolve_level(None), Ok(Some(3)));
    /// assert_eq!(Compression::Zstd.resolve_level(Some(19)), Ok(Some(19)));
    /// assert!(Compression::Gzip.resolve_level(Some(10)).is_err());
    /// assert!(Compression::None.resolve_level(Some(1)).is_err());
    /// assert_eq!(Compression::None.resolve_level(None), Ok(None));
    /// ```
    pub fn resolve_level(self, level: Option<u32>) -> Result<Option<u32>, CompressionLevelError> {
        let Some(level) = level else {
            return Ok(self.default_level());
        };
        match self.level_range() {
            None => Err(CompressionLevelError::NoCompression { level }),
            Some((min, max)) if level < min || level > max => {
                Err(CompressionLevelError::OutOfRange {
                    algorithm: self.cli_label(),
                    level,
                    min,
                    max,
                })
            }
            Some(_) => Ok(Some(level)),
        }
    }
}

/// Error returned when a compression level does not fit the algorithm.
#[derive(Debug, Error, Eq, PartialEq)]
pub enum CompressionLevelError {
    /// A level was requested while compression is disabled.
    #[error(
        "Compression level {level} requires a compression algorithm (--compress Brotli, GZip, or Zstd)"
    )]
    NoCompression {
        /// The requested level.
        level: u32,
    },
    /// The level is outside the algorithm's accepted range.
    #[error("Invalid compression level {level} for {algorithm} (accepted: {min}-{max})")]
    OutOfRange {
        /// Algorithm label, as printed by the CLI.
        algorithm: &'static str,
        /// The requested level.
        level: u32,
        /// Smallest accepted level.
        min: u32,
        /// Largest accepted level.
        max: u32,
    },
}

/// Compression algorithm plus the effective level used to encode stripes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PayloadCodec {
    compression: Compression,
    level: u32,
}

impl From<Compression> for PayloadCodec {
    fn from(compression: Compression) -> Self {
        Self {
            compression,
            level: compression.default_level().unwrap_or(0),
        }
    }
}

impl PayloadCodec {
    /// Build a codec, validating an explicit level against the algorithm.
    pub(crate) fn new(
        compression: Compression,
        level: Option<u32>,
    ) -> Result<Self, CompressionLevelError> {
        let level = compression.resolve_level(level)?.unwrap_or(0);
        Ok(Self { compression, level })
    }

    /// The algorithm recorded in the manifest (`DOCOMPRESS`).
    pub(crate) const fn compression(self) -> Compression {
        self.compression
    }

    /// Append `bytes` encoded with this codec to `out`.
    ///
    /// Each call produces one self-contained gzip member, Brotli stream or
    /// Zstd frame that the runtime prelude decodes with Node's zlib defaults.
    /// Errors carry a short message naming the failed step.
    pub(crate) fn encode_into(self, out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), String> {
        match self.compression {
            Compression::None => {
                out.extend_from_slice(bytes);
                Ok(())
            }
            Compression::Gzip => {
                let mut encoder =
                    flate2::write::GzEncoder::new(out, flate2::Compression::new(self.level));
                encoder
                    .write_all(bytes)
                    .map_err(|error| format!("gzip write failed: {error}"))?;
                encoder
                    .finish()
                    .map_err(|error| format!("gzip finish failed: {error}"))?;
                Ok(())
            }
            Compression::Brotli => {
                // DECISION: Node's `createBrotliCompress()` uses zlib's
                // default Brotli parameters; the Rust port defaults to the
                // `brotli` crate's max quality (11), overridable with
                // `--compress-level`. Keep lgwin 22 (4 MiB): a 16 MiB window (24, still
                // decodable by Node without BROTLI_DECODER_PARAM_LARGE_WINDOW)
                // measured byte-identical because each stripe is one file, and
                // the brotli crate's text/font mode hints made no difference.
                let mut reader = brotli::CompressorReader::new(bytes, 4096, self.level, 22);
                reader
                    .read_to_end(out)
                    .map_err(|error| format!("brotli compression failed: {error}"))?;
                Ok(())
            }
            Compression::Zstd => {
                // DECISION: the JS producer compresses through Node's
                // `createZstdCompress()` and therefore needs a Node >= 22.15
                // build host; the Rust port encodes natively with libzstd, so
                // only the produced binary keeps the Node >= 22.15
                // requirement (enforced by the runtime prelude). One-shot
                // compression knows the stripe size up front, so libzstd
                // records it in the frame header and fits its window and
                // tables to the stripe: smaller output than the unsized
                // streaming encoder at the same level, and the window never
                // exceeds Node's default `windowLogMax` (27), even at level 22.
                let level = i32::try_from(self.level)
                    .map_err(|error| format!("zstd level out of range: {error}"))?;
                let compressed =
                    with_zstd_compressor(level, |compressor| compressor.compress(bytes))
                        .map_err(|error| format!("zstd compression failed: {error}"))?;
                out.extend_from_slice(&compressed);
                Ok(())
            }
        }
    }
}

thread_local! {
    /// Per-thread Zstd context, reused across stripes of the same level.
    static ZSTD_COMPRESSOR: RefCell<Option<(i32, zstd::bulk::Compressor<'static>)>> =
        const { RefCell::new(None) };
}

/// Run `compress` with this thread's Zstd context for `level`.
///
/// Creating a context allocates and initializes its match tables, which
/// dominated the cost of the thousands of small stripes; reusing one per
/// payload worker thread produces identical bytes (every one-shot call starts
/// a fresh frame) in about half the CPU time.
fn with_zstd_compressor<T>(
    level: i32,
    compress: impl FnOnce(&mut zstd::bulk::Compressor<'static>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    ZSTD_COMPRESSOR.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            // Not reachable (no re-entrant use); fall back to a fresh context.
            return compress(&mut zstd::bulk::Compressor::new(level)?);
        };
        let compressor = match slot.take() {
            Some((cached, compressor)) if cached == level => compressor,
            _ => zstd::bulk::Compressor::new(level)?,
        };
        let (_, compressor) = slot.insert((level, compressor));
        compress(compressor)
    })
}

impl FromStr for Compression {
    type Err = CompressionParseError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "gzip" | "gz" => Ok(Self::Gzip),
            "brotli" | "br" => Ok(Self::Brotli),
            "zstd" | "zs" => Ok(Self::Zstd),
            _ => Err(CompressionParseError {
                value: value.to_owned(),
            }),
        }
    }
}

/// Error returned when a compression name is not supported.
#[derive(Debug, Error, Eq, PartialEq)]
#[error(
    "Invalid compression algorithm \"{value}\" (accepted: None/none, Brotli/br, GZip/gz/gzip, or Zstd/zs/zstd)"
)]
pub struct CompressionParseError {
    value: String,
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::{Compression, CompressionLevelError, PayloadCodec};

    /// Mixed sample: repetitive text, a few KiB of noise, and a tiny tail.
    fn sample() -> Vec<u8> {
        let mut bytes = b"module.exports = function () { return 42; };\n".repeat(400);
        let mut state = 0x2545_f491_u32;
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            bytes.push(state.to_le_bytes()[0]);
        }
        bytes.extend_from_slice(b"end");
        bytes
    }

    fn decode(compression: Compression, encoded: &[u8]) -> std::io::Result<Vec<u8>> {
        let mut out = Vec::new();
        match compression {
            Compression::None => out.extend_from_slice(encoded),
            Compression::Gzip => {
                flate2::read::GzDecoder::new(encoded).read_to_end(&mut out)?;
            }
            Compression::Brotli => {
                brotli::Decompressor::new(encoded, 4096).read_to_end(&mut out)?;
            }
            Compression::Zstd => {
                // Mirror Node's zlib.zstdDecompress default window limit.
                let mut decoder = zstd::stream::read::Decoder::new(encoded)?;
                decoder.window_log_max(27)?;
                decoder.read_to_end(&mut out)?;
            }
        }
        Ok(out)
    }

    #[test]
    fn every_accepted_level_round_trips() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = sample();
        for compression in [
            Compression::None,
            Compression::Gzip,
            Compression::Brotli,
            Compression::Zstd,
        ] {
            let levels: Vec<Option<u32>> = match compression.level_range() {
                Some((min, max)) => (min..=max).map(Some).chain([None]).collect(),
                None => vec![None],
            };
            for level in levels {
                let codec = PayloadCodec::new(compression, level)?;
                for input in [&bytes[..], b"", b"x"] {
                    let mut out = b"prefix".to_vec();
                    codec.encode_into(&mut out, input)?;
                    assert_eq!(&out[..6], b"prefix", "{compression:?} {level:?}");
                    assert_eq!(
                        decode(compression, &out[6..])?,
                        input,
                        "{compression:?} level {level:?}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn default_levels_match_historical_encoders() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = sample();

        let mut gzip = Vec::new();
        PayloadCodec::from(Compression::Gzip).encode_into(&mut gzip, &bytes)?;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&bytes)?;
        assert_eq!(gzip, encoder.finish()?);

        let mut brotli = Vec::new();
        PayloadCodec::from(Compression::Brotli).encode_into(&mut brotli, &bytes)?;
        let mut expected = Vec::new();
        brotli::CompressorReader::new(&bytes[..], 4096, 11, 22).read_to_end(&mut expected)?;
        assert_eq!(brotli, expected);

        assert_eq!(
            PayloadCodec::from(Compression::Zstd),
            PayloadCodec::new(Compression::Zstd, Some(3))?
        );
        Ok(())
    }

    #[test]
    fn zstd_frames_record_content_size() -> Result<(), Box<dyn std::error::Error>> {
        let bytes = sample();
        for level in [1, 3, 19, 22] {
            let mut out = Vec::new();
            PayloadCodec::new(Compression::Zstd, Some(level))?.encode_into(&mut out, &bytes)?;
            assert_eq!(
                zstd::zstd_safe::get_frame_content_size(&out).ok(),
                Some(Some(bytes.len() as u64)),
                "level {level}"
            );
        }
        Ok(())
    }

    #[test]
    fn levels_are_validated_per_algorithm() {
        assert_eq!(Compression::Gzip.resolve_level(Some(9)), Ok(Some(9)));
        assert_eq!(Compression::Brotli.resolve_level(Some(0)), Ok(Some(0)));
        assert_eq!(
            Compression::Gzip.resolve_level(Some(0)),
            Err(CompressionLevelError::OutOfRange {
                algorithm: "GZip",
                level: 0,
                min: 1,
                max: 9
            })
        );
        assert!(Compression::Brotli.resolve_level(Some(12)).is_err());
        assert!(Compression::Zstd.resolve_level(Some(23)).is_err());
        assert!(Compression::Zstd.resolve_level(Some(0)).is_err());
        assert_eq!(
            Compression::None.resolve_level(Some(3)),
            Err(CompressionLevelError::NoCompression { level: 3 })
        );
        assert!(PayloadCodec::new(Compression::Gzip, Some(10)).is_err());
        assert_eq!(
            Compression::Zstd
                .resolve_level(Some(30))
                .map_err(|error| error.to_string()),
            Err("Invalid compression level 30 for Zstd (accepted: 1-22)".to_owned())
        );
    }
}
