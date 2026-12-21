use std::collections::HashMap;
use std::path::Path;

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::ImageMetadata;
use crate::common::writer::FormatWriter;

/// Auto-detecting image writer. Choose an output format by file extension.
pub struct ImageWriter {
    inner: Box<dyn FormatWriter>,
    expected_planes: u32,
    expected_plane_len: usize,
    written_planes: HashMap<u32, u64>,
    written_count: u32,
    closed: bool,
}

fn writer_for(path: &Path) -> Option<Box<dyn FormatWriter>> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        name.as_str(),
        n if n.ends_with(".ome.tif")
            || n.ends_with(".ome.tiff")
            || n.ends_with(".ome.tf2")
            || n.ends_with(".ome.tf8")
            || n.ends_with(".ome.btf")
    ) {
        return Some(Box::new(crate::tiff::TiffWriter::new().with_auto_ome_xml()));
    }

    let writers = crate::writer_order::all_writers();
    writers.into_iter().find(|w| w.is_this_type(path))
}

fn unsupported_native_writer_reason(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "lif" | "nd2" | "czi" => Some(format!(
            "native .{ext} writing is not registered: the local Bio-Formats writer list has no LIF/ND2/CZI writer to translate; use OME-TIFF/TIFF for export"
        )),
        _ => None,
    }
}

fn writer_for_or_error(path: &Path) -> Result<Box<dyn FormatWriter>> {
    writer_for(path).ok_or_else(|| {
        BioFormatsError::UnsupportedFormat(
            unsupported_native_writer_reason(path).unwrap_or_else(|| path.display().to_string()),
        )
    })
}

impl ImageWriter {
    fn expected_plane_count(meta: &ImageMetadata) -> Result<u32> {
        let effective_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
        let dimension_planes = meta
            .size_z
            .max(1)
            .checked_mul(effective_c)
            .and_then(|v| v.checked_mul(meta.size_t.max(1)))
            .ok_or_else(|| {
                BioFormatsError::Format("writer metadata plane count overflows u32".into())
            })?;
        let image_count = meta.image_count.max(1);
        if image_count > dimension_planes {
            return Err(BioFormatsError::Format(format!(
                "writer metadata image_count {image_count} exceeds dimensional plane count {dimension_planes}"
            )));
        }
        Ok(dimension_planes)
    }

    fn validate_stack_support(writer: &dyn FormatWriter, meta: &ImageMetadata) -> Result<u32> {
        let expected_planes = Self::expected_plane_count(meta)?;
        if expected_planes > 1 && !writer.can_do_stacks() {
            return Err(BioFormatsError::Format(format!(
                "writer does not support stacks: metadata requires {expected_planes} planes"
            )));
        }
        Ok(expected_planes)
    }

    fn validate_save_plane_count(expected_planes: u32, actual_planes: usize) -> Result<()> {
        if actual_planes != expected_planes as usize {
            return Err(BioFormatsError::Format(format!(
                "writer received {actual_planes} planes, expected {expected_planes}"
            )));
        }
        Ok(())
    }

    fn expected_plane_len(meta: &ImageMetadata) -> Result<usize> {
        crate::common::writer::expected_plane_len(meta)
    }

    fn input_layout(
        path: &Path,
        writer: &dyn FormatWriter,
        meta: &ImageMetadata,
    ) -> Result<(u32, usize)> {
        // V3Draw supports multiple groups of RGB samples in one volume.
        // Its logical channel count and sample width must agree with the
        // direct writer for both streamed and whole-stack writes.
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("v3draw"))
        {
            return crate::formats::v3draw::input_layout(meta);
        }
        Ok((
            Self::validate_stack_support(writer, meta)?,
            Self::expected_plane_len(meta)?,
        ))
    }

    fn validate_save_plane_sizes(expected_len: usize, planes: &[Vec<u8>]) -> Result<()> {
        for (plane_index, plane) in planes.iter().enumerate() {
            if plane.len() < expected_len {
                return Err(BioFormatsError::Format(format!(
                    "writer plane {plane_index} has {} bytes, expected {expected_len} bytes or more",
                    plane.len()
                )));
            }
        }
        Ok(())
    }

    /// Write an OME-TIFF file with embedded OME-XML metadata.
    pub fn save_ome_tiff(
        path: &Path,
        meta: &ImageMetadata,
        ome: &crate::common::ome_metadata::OmeMetadata,
        planes: &[Vec<u8>],
    ) -> Result<()> {
        // Validate the supplied planes before expanding one OME channel
        // per logical channel and serializing the acquisition history.
        let mut w = crate::tiff::TiffWriter::new();
        let expected_planes = Self::validate_stack_support(&w, meta)?;
        Self::validate_save_plane_count(expected_planes, planes.len())?;
        let expected_plane_len = Self::expected_plane_len(meta)?;
        Self::validate_save_plane_sizes(expected_plane_len, planes)?;
        w.set_metadata(meta)?;
        // Embed the TIFF plane mapping just as the automatic OME path does.
        w.set_ome_metadata(ome)?;
        w.set_id(path)?;
        for (i, plane) in planes.iter().enumerate() {
            w.save_bytes(i as u32, &plane[..expected_plane_len])?;
        }
        w.close()
    }

    /// Convenience: write all planes in one call.
    pub fn save(path: &Path, meta: &ImageMetadata, planes: &[Vec<u8>]) -> Result<()> {
        let mut w = writer_for_or_error(path)?;
        let (expected_planes, expected_plane_len) = Self::input_layout(path, w.as_ref(), meta)?;
        Self::validate_save_plane_count(expected_planes, planes.len())?;
        Self::validate_save_plane_sizes(expected_plane_len, planes)?;
        w.set_metadata(meta)?;
        w.set_id(path)?;
        for (i, plane) in planes.iter().enumerate() {
            w.save_bytes(i as u32, &plane[..expected_plane_len])?;
        }
        w.close()
    }

    /// Lower-level: stream planes manually.
    pub fn open(path: &Path, meta: &ImageMetadata) -> Result<Self> {
        let mut w = writer_for_or_error(path)?;
        let (expected_planes, expected_plane_len) = Self::input_layout(path, w.as_ref(), meta)?;
        w.set_metadata(meta)?;
        w.set_id(path)?;
        Ok(ImageWriter {
            inner: w,
            expected_planes,
            expected_plane_len,
            written_planes: HashMap::new(),
            written_count: 0,
            closed: false,
        })
    }

    pub fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        if self.closed {
            return Err(BioFormatsError::Format("writer already closed".into()));
        }
        if plane_index >= self.expected_planes {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        if self.expected_planes > 1 && !self.inner.can_do_stacks() {
            return Err(BioFormatsError::Format(format!(
                "writer does not support stacks: metadata requires {} planes",
                self.expected_planes
            )));
        }
        if data.len() < self.expected_plane_len {
            return Err(BioFormatsError::Format(format!(
                "writer plane {plane_index} has {} bytes, expected {} bytes or more",
                data.len(),
                self.expected_plane_len
            )));
        }
        // Only retain sparse blocks for successful writes. A rejected plane
        // must not grow the map when callers retry different stack positions.
        let mask = 1u64 << (plane_index % 64);
        let block = self.written_planes.entry(plane_index / 64);
        if matches!(&block, std::collections::hash_map::Entry::Occupied(e) if *e.get() & mask != 0)
        {
            return Err(BioFormatsError::Format(format!(
                "plane {plane_index} was already written"
            )));
        }
        self.inner
            .save_bytes(plane_index, &data[..self.expected_plane_len])?;
        *block.or_default() |= mask;
        self.written_count += 1;
        Ok(())
    }

    pub fn close(&mut self) -> Result<()> {
        if self.closed {
            return Err(BioFormatsError::Format("writer already closed".into()));
        }
        if self.written_count != self.expected_planes {
            return Err(BioFormatsError::Format(format!(
                "writer wrote {} planes, expected {}",
                self.written_count, self.expected_planes
            )));
        }
        self.inner.close()?;
        self.written_planes = HashMap::new();
        self.closed = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ome_tiff_writes_pixel_mapping_and_rejects_mismatched_samples() {
        use crate::common::metadata::MetadataValue;
        use crate::common::ome_metadata::OmeMetadata;
        use crate::tiff::{ifd::tag, parser::TiffParser};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mapped.ome.tif");
        let mut meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_z: 1,
            size_c: 1,
            size_t: 1,
            image_count: 1,
            pixel_type: crate::PixelType::Uint8,
            ..Default::default()
        };
        let mut ome = OmeMetadata::from_image_metadata(&meta);
        ImageWriter::save_ome_tiff(&path, &meta, &ome, &[vec![42]]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut parser = TiffParser::new(std::io::BufReader::new(file)).unwrap();
        let ifds = parser.read_ifds().unwrap();
        let xml = ifds[0].get_str(tag::IMAGE_DESCRIPTION).unwrap();
        assert!(xml.contains("<TiffData/>"));
        assert!(!xml.contains("<MetadataOnly/>"));

        let invalid = dir.path().join("invalid.ome.tif");
        ome.images[0].channels[0].samples_per_pixel = 3;
        assert!(ImageWriter::save_ome_tiff(&invalid, &meta, &ome, &[vec![42]]).is_err());
        meta.is_rgb = true;
        meta.is_interleaved = true;
        meta.series_metadata
            .insert("rgb_channel_count".into(), MetadataValue::Int(3));
        for channels in [4, 6] {
            meta.size_c = channels;
            let planes = [vec![0; channels as usize]];
            assert!(ome.verify_minimum_populated(&meta, 0).is_err());
            assert!(ImageWriter::open(&invalid, &meta).is_err());
            assert!(ImageWriter::save(&invalid, &meta, &planes).is_err());
            assert!(ImageWriter::save_ome_tiff(&invalid, &meta, &ome, &planes).is_err());
            assert!(!invalid.exists());
        }
    }

    #[test]
    fn ome_save_validates_the_stack_before_expanding_channels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.ome.tif");
        let meta = ImageMetadata {
            size_x: 1,
            size_y: 1,
            size_c: 1024,
            size_z: 1,
            size_t: 1,
            image_count: 1,
            is_rgb: false,
            ..Default::default()
        };
        let err = ImageWriter::save_ome_tiff(&path, &meta, &Default::default(), &[]).unwrap_err();
        assert!(err.to_string().contains("received 0 planes, expected 1024"));
        assert!(!path.exists());
    }

    #[test]
    fn oversized_planes_are_rejected_before_opening_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.bmp");
        let mut meta = ImageMetadata {
            size_x: 1 << 31,
            size_y: 1 << 31,
            size_c: 3,
            size_z: 1,
            size_t: 1,
            image_count: 1,
            is_rgb: true,
            pixel_type: crate::PixelType::Uint8,
            ..Default::default()
        };
        // Three channels exceed isize on 64-bit, four wrap a u64 to zero.
        for channels in [3, 4] {
            meta.size_c = channels;
            assert!(ImageWriter::expected_plane_len(&meta).is_err());
            assert!(ImageWriter::open(&path, &meta).is_err());
            assert!(ImageWriter::save(&path, &meta, &[vec![]]).is_err());
            assert!(!path.exists());
        }
    }

    #[test]
    fn v3draw_grouped_rgb_uses_same_input_layout_for_save_and_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("groups.V3DRAW");
        let meta = ImageMetadata {
            size_x: 2,
            size_y: 1,
            size_c: 6,
            size_z: 1,
            size_t: 1,
            image_count: 2,
            is_rgb: true,
            is_interleaved: true,
            pixel_type: crate::PixelType::Uint8,
            ..Default::default()
        };
        let planes = [vec![1, 2, 3, 4, 5, 6], vec![7, 8, 9, 10, 11, 12]];
        ImageWriter::save(&path, &meta, &planes).unwrap();
        let expected = std::fs::read(&path).unwrap();
        assert_eq!(&expected[43..], &[1, 4, 2, 5, 3, 6, 7, 10, 8, 11, 9, 12]);
        let mut writer = ImageWriter::open(&path, &meta).unwrap();
        assert!(writer.save_bytes(1, &[]).is_err());
        assert_eq!(writer.written_planes.capacity(), 0);
        writer.save_bytes(1, &planes[1]).unwrap();
        assert!(writer.save_bytes(1, &planes[1]).is_err());
        assert!(writer.close().is_err());
        writer.save_bytes(0, &planes[0]).unwrap();
        writer.close().unwrap();
        assert_eq!(writer.written_planes.capacity(), 0);
        assert!(writer.save_bytes(0, &planes[0]).is_err());
        assert_eq!(std::fs::read(path).unwrap(), expected);
    }
}
