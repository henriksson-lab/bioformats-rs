use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata};
use crate::common::ome_metadata::OmeMetadata;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;
use std::path::{Path, PathBuf};

pub struct JpegReader {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    pixels: Option<Vec<u8>>,
}

impl JpegReader {
    pub fn new() -> Self {
        JpegReader {
            path: None,
            meta: None,
            pixels: None,
        }
    }
}

impl Default for JpegReader {
    fn default() -> Self {
        Self::new()
    }
}

fn load_jpeg(path: &Path) -> Result<(ImageMetadata, Vec<u8>)> {
    use image::GenericImageView;
    // Java decodes through ImageIO (libjpeg 6b), which `decompress_jpeg`
    // matches sample for sample for 1- and 3-component frames; anything else
    // it leaves to the `image` crate below.
    let bytes = std::fs::read(path).map_err(BioFormatsError::Io)?;
    let mut fast: Option<(u32, u32, u32, Vec<u8>)> = None;
    let mut header = jpeg_decoder::Decoder::new(bytes.as_slice());
    if header.read_info().is_ok() {
        if let (Some(info), Ok(decoded)) =
            (header.info(), crate::common::codec::decompress_jpeg(&bytes))
        {
            let (w, h) = (info.width as u32, info.height as u32);
            let plane = w as usize * h as usize;
            if decoded.len() == plane || decoded.len() == 3 * plane {
                let size_c = (decoded.len() / plane.max(1)) as u32;
                fast = Some((w, h, size_c, decoded));
            }
        }
    }
    let (w, h, size_c, interleaved) = match fast {
        Some(v) => v,
        None => {
            // Java decodes through ImageIO with no fixed allocation cap (and
            // switches to TileJPEGReader above 8192x8192). The image crate's
            // default 512 MiB decode limit would otherwise reject large but
            // valid JPEGs.
            let file = std::io::BufReader::new(
                std::fs::File::open(path).map_err(BioFormatsError::Io)?,
            );
            let mut decoder = image::ImageReader::with_format(file, image::ImageFormat::Jpeg);
            decoder.no_limits();
            let img = decoder
                .decode()
                .map_err(|e| BioFormatsError::Format(e.to_string()))?;
            let (w, h) = img.dimensions();
            if img.color().channel_count() > 1 {
                let raw = match img {
                    image::DynamicImage::ImageRgb8(rgb) => rgb.into_raw(),
                    other => other.to_rgb8().into_raw(),
                };
                (w, h, 3, raw)
            } else {
                (w, h, 1, img.to_luma8().into_raw())
            }
        }
    };
    // Java's JPEGReader reports isInterleaved() == false: openBytes returns
    // the plane with channels separated (all R, then all G, then all B).
    let planar = if size_c == 3 {
        let plane = (w as usize) * (h as usize);
        let mut planar = vec![0u8; interleaved.len()];
        for (i, px) in interleaved.as_chunks::<3>().0.iter().enumerate() {
            planar[i] = px[0];
            planar[plane + i] = px[1];
            planar[2 * plane + i] = px[2];
        }
        planar
    } else {
        interleaved
    };
    let meta = ImageMetadata {
        size_x: w,
        size_y: h,
        size_z: 1,
        size_c,
        size_t: 1,
        pixel_type: PixelType::Uint8,
        bits_per_pixel: 8,
        image_count: 1,
        dimension_order: DimensionOrder::XYCZT,
        is_rgb: size_c > 1,
        is_interleaved: false,
        is_indexed: false,
        // Java's DelegateReader (ImageIO path) reports little-endian == false.
        is_little_endian: false,
        resolution_count: 1,
        ..Default::default()
    };
    Ok((meta, planar))
}

impl FormatReader for JpegReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "jpe"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.len() >= 4
            && header[0] == 0xff
            && header[1] == 0xd8
            && header[2] == 0xff
            && (header[3] & 0xf0) != 0
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let (mut meta, pixels) = load_jpeg(path)?;
        // ImageIOReader.initFile (DefaultJPEGReader): m.falseColor = false
        meta.false_color = false;
        self.path = Some(path.to_path_buf());
        self.meta = Some(meta);
        self.pixels = Some(pixels);
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.path = None;
        self.meta = None;
        self.pixels = None;
        Ok(())
    }

    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() || s != 0 {
            Err(BioFormatsError::SeriesOutOfRange(s))
        } else {
            Ok(())
        }
    }
    fn series(&self) -> usize {
        0
    }

    fn metadata(&self) -> &ImageMetadata {
        self.meta
            .as_ref()
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (w, h) = (meta.size_x, meta.size_y);
        self.open_bytes_region(plane_index, 0, 0, w, h)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        if plane_index != 0 {
            return Err(BioFormatsError::PlaneOutOfRange(plane_index));
        }
        // Crop from the decoded plane without copying the whole image first.
        let full = self.pixels.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        validate_region("JPEG", meta.size_x, meta.size_y, x, y, w, h)?;
        // Pixels are stored channel-separated (planar). Crop each channel's
        // plane independently and concatenate so the output stays planar,
        // matching Java's isInterleaved()==false layout.
        let sx = meta.size_x as usize;
        let channel = sx * meta.size_y as usize;
        let channels = meta.size_c as usize;
        let mut out = Vec::with_capacity(channels * (w as usize) * (h as usize));
        for c in 0..channels {
            let base = c * channel;
            for row in 0..h as usize {
                let start = base + (y as usize + row) * sx + x as usize;
                out.extend_from_slice(&full[start..start + w as usize]);
            }
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let tw = meta.size_x.min(256);
        let th = meta.size_y.min(256);
        let tx = (meta.size_x - tw) / 2;
        let ty = (meta.size_y - th) / 2;
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        // Java's JPEGReader sets the OME image name to the source filename.
        if let Some(name) = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            if let Some(img) = ome.images.first_mut() {
                img.name = Some(name.to_string());
            }
        }
        Some(ome)
    }
}

use crate::common::writer::FormatWriter;

pub struct JpegWriter {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    quality: u8,
    wrote: bool,
}

impl JpegWriter {
    pub fn new() -> Self {
        JpegWriter {
            path: None,
            meta: None,
            quality: 90,
            wrote: false,
        }
    }
    pub fn with_quality(mut self, q: u8) -> Self {
        self.quality = q;
        self
    }
}

impl Default for JpegWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatWriter for JpegWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "jpe"))
            .unwrap_or(false)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        let logical_c = if meta.is_rgb { 1 } else { meta.size_c.max(1) };
        let required_planes = meta
            .size_z
            .max(1)
            .checked_mul(logical_c)
            .and_then(|v| v.checked_mul(meta.size_t.max(1)))
            .ok_or_else(|| BioFormatsError::Format("JPEG writer plane count overflow".into()))?;
        if required_planes > 1 || meta.image_count > 1 {
            return Err(BioFormatsError::UnsupportedFormat(
                "JPEG writer supports only one plane".into(),
            ));
        }
        if meta.pixel_type != PixelType::Uint8 {
            return Err(BioFormatsError::UnsupportedFormat(
                "JPEG writer only supports Uint8".into(),
            ));
        }
        self.meta = Some(meta.clone());
        self.wrote = false;
        Ok(())
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.meta
            .as_ref()
            .ok_or_else(|| BioFormatsError::Format("set_metadata first".into()))?;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.path.is_some() && !self.wrote {
            return Err(BioFormatsError::Format(
                "JPEG writer closed before plane 0 was written".into(),
            ));
        }
        self.path = None;
        self.meta = None;
        self.wrote = false;
        Ok(())
    }

    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        if plane_index != 0 {
            return Err(BioFormatsError::Format(
                "JPEG writer supports only one plane".into(),
            ));
        }
        if self.wrote {
            return Err(BioFormatsError::Format(
                "JPEG writer already wrote plane 0".into(),
            ));
        }
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (w, h) = (meta.size_x, meta.size_y);
        let spp = meta.size_c as usize;
        let pixels = crate::common::writer::to_interleaved_samples(meta, data)?;

        let img: image::DynamicImage = match spp {
            1 => image::GrayImage::from_raw(w, h, pixels)
                .map(image::DynamicImage::ImageLuma8)
                .ok_or_else(|| BioFormatsError::InvalidData("bad data length".into()))?,
            3 => image::RgbImage::from_raw(w, h, pixels)
                .map(image::DynamicImage::ImageRgb8)
                .ok_or_else(|| BioFormatsError::InvalidData("bad data length".into()))?,
            _ => {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "JPEG writer: unsupported spp={}",
                    spp
                )))
            }
        };

        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
            std::fs::File::create(path).map_err(BioFormatsError::Io)?,
            self.quality,
        );
        img.write_with_encoder(encoder)
            .map_err(|e| BioFormatsError::Format(e.to_string()))?;
        self.wrote = true;
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        false
    }
}
