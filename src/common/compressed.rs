use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Whether a level can expose source lossy-compressed blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressedExtractionSupport {
    Supported(CompressedLevelInfo),
    NotSupported { reason: String },
}

/// Metadata for a level that can expose compressed blocks for one logical plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedLevelInfo {
    pub plane_index: u32,
    pub level: u32,
    pub width: u64,
    pub height: u64,
    pub tile_width: u32,
    pub tile_height: u32,
    pub tiles_across: u64,
    pub tiles_down: u64,
    pub codec: LossyCodec,
    pub modes: Vec<CompressedTileMode>,
    pub constraints: Vec<CompressedExtractionConstraint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LossyCodec {
    Jpeg {
        color_space: JpegColorSpace,
        subsampling: Option<JpegSubsampling>,
    },
    JpegPlanes {
        planes: Vec<JpegPlaneInfo>,
    },
    Jpeg2000 {
        container: Jpeg2000Container,
    },
    JpegXr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JpegPlaneInfo {
    pub channel: ColorChannel,
    pub color_space: JpegColorSpace,
    pub subsampling: Option<JpegSubsampling>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorChannel {
    Red,
    Green,
    Blue,
    Alpha,
    Gray,
    Unknown(u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JpegColorSpace {
    Rgb,
    YCbCr,
    Gray,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JpegSubsampling {
    Cs444,
    Cs422,
    Cs420,
    Other { horizontal: u16, vertical: u16 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Jpeg2000Container {
    Codestream,
    Jp2,
    Unknown,
}

/// How the returned compressed bytes relate to the source data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressedTileMode {
    /// Exact source bytes already stored by the source format.
    OriginalBytes,
    /// A new JPEG stream produced without pixel-domain decode/recompress.
    DerivedLosslessJpeg,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressedExtractionConstraint {
    RequiresCustomZarrCodec,
    EdgeTilesMayBePartial,
    FragmentedSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressedBytes {
    Owned(Vec<u8>),
    FileRange {
        path: PathBuf,
        offset: u64,
        length: u64,
    },
    FileRanges {
        ranges: Vec<CompressedFileRange>,
    },
    Planes {
        planes: Vec<CompressedPlane>,
    },
}

impl CompressedBytes {
    /// Reuse an open decoder when extracting successive frames. Opening
    /// each range separately would inflate all preceding frames again.
    pub(crate) fn from_open_input_range(
        file: &mut crate::common::io::InputFile,
        path: &Path,
        offset: u64,
        length: u64,
    ) -> std::io::Result<Self> {
        if !file.is_compressed() {
            return Ok(Self::FileRange {
                path: path.to_owned(),
                offset,
                length,
            });
        }
        Self::read_ranges(file, std::iter::once((offset, length)))
    }

    /// FileRange offsets must address physical bytes. Offsets in a gzip
    /// or bzip2 stream address its decoded contents instead. Materialize
    /// only the requested block, preserving its original inner codec.
    #[cfg(any(feature = "gpl", test))]
    pub(crate) fn from_input_range(path: &Path, offset: u64, length: u64) -> std::io::Result<Self> {
        Self::from_input_ranges(path, std::iter::once((offset, length)))
    }

    pub(crate) fn from_input_ranges(
        path: &Path,
        mut ranges: impl ExactSizeIterator<Item = (u64, u64)>,
    ) -> std::io::Result<Self> {
        if !crate::common::io::is_compressed_input(path)? {
            if ranges.len() == 1 {
                let (offset, length) = ranges.next().unwrap();
                return Ok(Self::FileRange {
                    path: path.to_owned(),
                    offset,
                    length,
                });
            }
            return Ok(Self::FileRanges {
                ranges: ranges
                    .map(|(offset, length)| CompressedFileRange {
                        path: path.to_owned(),
                        offset,
                        length,
                    })
                    .collect(),
            });
        }
        let mut file = crate::common::io::InputFile::open(path)?;
        Self::read_ranges(&mut file, ranges)
    }

    pub(crate) fn read_ranges(
        file: &mut (impl Read + Seek),
        ranges: impl Iterator<Item = (u64, u64)>,
    ) -> std::io::Result<Self> {
        let mut bytes = Vec::new();
        for (offset, length) in ranges {
            file.seek(SeekFrom::Start(offset))?;
            let n = file.by_ref().take(length).read_to_end(&mut bytes)?;
            if n as u64 != length {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
        }
        Ok(Self::Owned(bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedFileRange {
    pub path: PathBuf,
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedPlane {
    pub channel: ColorChannel,
    pub bytes: CompressedPlaneBytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompressedPlaneBytes {
    Owned(Vec<u8>),
    FileRange {
        path: PathBuf,
        offset: u64,
        length: u64,
    },
    FileRanges {
        ranges: Vec<CompressedFileRange>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedTile {
    pub plane_index: u32,
    pub level: u32,
    pub col: u64,
    pub row: u64,
    pub origin_x: u64,
    pub origin_y: u64,
    pub width: u32,
    pub height: u32,
    pub nominal_tile_width: u32,
    pub nominal_tile_height: u32,
    pub codec: LossyCodec,
    pub mode: CompressedTileMode,
    pub bytes: CompressedBytes,
}

pub(crate) fn mode_allowed(
    preferred_modes: &[CompressedTileMode],
    mode: CompressedTileMode,
) -> bool {
    preferred_modes.is_empty() || preferred_modes.contains(&mode)
}

/// Java ICompressedTileReader geometry for the selected resolution. Tile
/// origins can be negative. Stored tiles can extend past the image edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileBounds {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileCodec {
    Png,
    Bmp,
    Passthrough,
    Jpeg,
    LosslessJpeg,
    Jpeg2000,
    DicomRle,
    Tiff(crate::tiff::ifd::Compression),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileGrid {
    pub columns: u32,
    pub rows: u32,
    pub first: TileBounds,
    /// Optional width of the final column and height of the final row.
    /// Synthetic grids can include remainder pixels in these tiles.
    pub last_size: Option<(u32, u32)>,
    pub codec: TileCodec,
}

impl TileGrid {
    pub fn bounding_box(&self, col: u32, row: u32) -> crate::Result<TileBounds> {
        use crate::error::BioFormatsError;
        if col >= self.columns || row >= self.rows {
            return Err(BioFormatsError::Format(format!(
                "Tile ({col},{row}) outside {}x{} grid",
                self.columns, self.rows
            )));
        }
        let coordinate = |origin: i64, index: u32, size: u32| {
            origin
                .checked_add_unsigned(u64::from(index) * u64::from(size))
                .ok_or_else(|| BioFormatsError::Format("Tile coordinate overflow".into()))
        };
        let (last_width, last_height) = self
            .last_size
            .unwrap_or((self.first.width, self.first.height));
        Ok(TileBounds {
            x: coordinate(self.first.x, col, self.first.width)?,
            y: coordinate(self.first.y, row, self.first.height)?,
            width: if col + 1 == self.columns {
                last_width
            } else {
                self.first.width
            },
            height: if row + 1 == self.rows {
                last_height
            } else {
                self.first.height
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn fragmented_ranges_use_logical_offsets_only_for_wrapped_files() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"AAabBBBcd";
        let ranges = [(2, 2), (7, 2)];
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(data).unwrap();
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        bz.write_all(data).unwrap();
        for (suffix, bytes) in [("gz", gz.finish().unwrap()), ("bz2", bz.finish().unwrap())] {
            let path = dir.path().join(format!("frames.dcm.{suffix}"));
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(
                CompressedBytes::from_input_ranges(&path, ranges.into_iter()).unwrap(),
                CompressedBytes::Owned(b"abcd".to_vec())
            );
            assert_eq!(
                CompressedBytes::from_input_range(&path, 7, 3)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
        let path = dir.path().join("plain.gz");
        std::fs::write(&path, data).unwrap();
        let bytes = CompressedBytes::from_input_ranges(&path, ranges.into_iter()).unwrap();
        assert!(matches!(bytes, CompressedBytes::FileRanges { ranges } if ranges.len() == 2));
    }
}
