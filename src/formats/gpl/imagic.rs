//! IMAGIC electron microscopy format reader (.hed + .img).
//!
//! IMAGIC-5 stores images as a pair of files:
//!   .hed — header file (one 1024-byte record per image, each as 256 int32 values)
//!   .img — pixel data file (images stored sequentially)
//!
//! Header record layout (matching the upstream Java ImagicReader):
//!   skip 16, then month/day/year/hour/minute/seconds (6×i32 = 24 bytes), skip 8
//!   off 48: sizeY (i32)
//!   off 52: sizeX (i32)
//!   off 56: 4-char ASCII type string ("REAL"=float32, "INTG"=uint16, "PACK"=uint8)

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

use crate::common::error::{BioFormatsError, Result};
use crate::common::io::read_scalar_region;
use crate::common::metadata::{
    DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions, MetadataValue,
};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;

const HDR_RECORD_BYTES: usize = 1024;
const IMAGE_NAME_OFFSET: u64 = 116;
// Offset 484 holds NIACTIVE, immediately before the three resolution fields.
const PHYSICAL_SIZE_X_OFFSET: usize = 488;
const PHYSICAL_SIZE_Y_OFFSET: usize = 492;
const PHYSICAL_SIZE_Z_OFFSET: usize = 496;

fn r_i32_le(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn r_f32_le(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn positive_i32_dim(value: i32, label: &str) -> Result<u32> {
    if value <= 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "IMAGIC {label} is non-positive ({value})"
        )));
    }
    Ok(value as u32)
}

fn imagic_pixel_type(type_str: &str) -> Result<(PixelType, u8)> {
    match type_str {
        "REAL" => Ok((PixelType::Float32, 32)),
        "INTG" => Ok((PixelType::Uint16, 16)),
        "PACK" => Ok((PixelType::Uint8, 8)),
        "COMP" => Err(BioFormatsError::UnsupportedFormat(
            "Unsupported pixel type 'COMP'".into(),
        )),
        "RECO" => Err(BioFormatsError::UnsupportedFormat(
            "Unsupported pixel type 'RECO'".into(),
        )),
        _ => Ok((PixelType::Int8, 8)),
    }
}

fn imagic_physical_size(value: f32) -> Option<f64> {
    let micrometers = value as f64 * 0.0001;
    if micrometers > f64::EPSILON && micrometers.is_finite() {
        Some(micrometers)
    } else {
        None
    }
}

fn companion(path: &Path, ext: &str) -> std::path::PathBuf {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(std::ffi::OsStr::new(ext)))
    {
        return path.to_owned();
    }
    let lower = path.with_extension(ext);
    if lower.exists() {
        lower
    } else {
        path.with_extension(ext.to_ascii_uppercase())
    }
}

pub struct ImagicReader {
    pixels: Option<File>,
    meta: Option<ImageMetadata>,
    image_name: Option<String>,
    physical_size_x: Option<f64>,
    physical_size_y: Option<f64>,
    physical_size_z: Option<f64>,
    metadata_options: MetadataOptions,
}

impl ImagicReader {
    pub fn new() -> Self {
        ImagicReader {
            pixels: None,
            meta: None,
            image_name: None,
            physical_size_x: None,
            physical_size_y: None,
            physical_size_z: None,
            metadata_options: MetadataOptions::default(),
        }
    }
}

impl Default for ImagicReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for ImagicReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        match ext.as_deref() {
            Some("hed") => true,
            Some("img") => companion(path, "hed").exists(),
            _ => false,
        }
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // The IMAGIC header has no fixed magic; upstream relies on the .hed
        // suffix plus the presence of a matching .img file.
        let _ = header;
        false
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let hed_path = companion(path, "hed");
        let img_path = companion(path, "img");
        let f = File::open(&hed_path)?;
        let file_len = f.metadata().map_err(BioFormatsError::Io)?.len();
        if file_len < HDR_RECORD_BYTES as u64 {
            return Err(BioFormatsError::Format(
                "IMAGIC header file is shorter than one record".into(),
            ));
        }
        let num_images = u32::try_from(file_len / HDR_RECORD_BYTES as u64)
            .map_err(|_| BioFormatsError::Format("IMAGIC stack has too many planes".into()))?;
        let mut f = BufReader::new(f);
        let mut rec = [0u8; HDR_RECORD_BYTES];
        let mut pixel_type = PixelType::Int8;
        let mut bpp = 8;
        // Only the type can carry over from earlier records. Extract the
        // remaining metadata once from the last record as in ImagicReader.
        for _ in 0..num_images {
            f.read_exact(&mut rec)?;
            let kind = std::str::from_utf8(&rec[56..60]).unwrap_or("");
            if matches!(kind, "REAL" | "INTG" | "PACK" | "COMP" | "RECO") {
                (pixel_type, bpp) = imagic_pixel_type(kind)?;
            }
        }
        let raw_size_y = r_i32_le(&rec, 48);
        let raw_size_x = r_i32_le(&rec, 52);
        let type_str = crate::common::io::read_cstring(&rec[56..60]);
        let name = crate::common::io::read_cstring(
            &rec[IMAGE_NAME_OFFSET as usize..IMAGE_NAME_OFFSET as usize + 80],
        );
        let last_name = Some(name.trim().to_owned());
        let physical_size_x = imagic_physical_size(r_f32_le(&rec, PHYSICAL_SIZE_X_OFFSET));
        let physical_size_y = imagic_physical_size(r_f32_le(&rec, PHYSICAL_SIZE_Y_OFFSET));
        let physical_size_z = imagic_physical_size(r_f32_le(&rec, PHYSICAL_SIZE_Z_OFFSET));
        let size_y = positive_i32_dim(raw_size_y, "height")?;
        let size_x = positive_i32_dim(raw_size_x, "width")?;
        let plane_bytes = (size_x as u64)
            .checked_mul(size_y as u64)
            .and_then(|v| v.checked_mul(pixel_type.bytes_per_sample() as u64))
            .ok_or_else(|| BioFormatsError::Format("IMAGIC plane byte count overflows".into()))?;
        let required_img_len = plane_bytes
            .checked_mul(u64::from(num_images))
            .ok_or_else(|| BioFormatsError::Format("IMAGIC pixel byte count overflows".into()))?;
        let pixels = File::open(&img_path)?;
        let img_len = pixels.metadata()?.len();
        if img_len < required_img_len {
            return Err(BioFormatsError::Format(format!(
                "IMAGIC pixel payload is truncated: need {required_img_len} bytes, found {img_len}"
            )));
        }

        let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
        meta_map.insert("format".into(), MetadataValue::String("IMAGIC-5 EM".into()));
        meta_map.insert("type".into(), MetadataValue::String(type_str));

        if self.metadata_options.level != MetadataLevel::Minimal {
            meta_map.insert(
                "Image name".into(),
                MetadataValue::String(name.trim().to_owned()),
            );
            for (key, offset) in [
                ("IXOLD", 60),
                ("IYOLD", 64),
                ("REF3D", 200),
                ("MIDENT", 204),
                ("EZSHIFT", 208),
                ("NALISUM", 232),
                ("PGROUP", 236),
                ("IMAGIC Version (IMAVERS)", 268),
                ("REALTYPE", 272),
                ("REF", 424),
                ("NUMEIGEN", 480),
                ("NIACTIVE", 484),
            ] {
                meta_map.insert(
                    key.into(),
                    MetadataValue::Int(r_i32_le(&rec, offset).into()),
                );
            }
            for (key, offset) in [
                ("Average density (AVDENS)", 68),
                ("SIGMA", 72),
                ("Maximum density (DENSMAX)", 84),
                ("Minimum density (DENSMIN)", 88),
                ("DEFOCUS1", 96),
                ("DEFOCUS2", 100),
                ("Defocus angle (DEFANGLE)", 104),
                ("SINOSTRT", 108),
                ("SINOEND", 112),
                ("CCC3D", 196),
                ("EALPHA", 212),
                ("EBETA", 216),
                ("EGAMMA", 220),
                ("ANGLE", 396),
                ("VOLTAGE (in kV)", 400),
                ("SPABERR (in mm)", 404),
                ("PCOHER", 408),
                ("CCC", 412),
                ("ERRAR", 416),
                ("ERR3D", 420),
                ("CLASSNO", 428),
                ("REPQUAL", 436),
                ("ZSHIFT", 440),
                ("XSHIFT", 444),
                ("YSHIFT", 448),
                ("NUMCLS", 452),
                ("OVQUAL", 456),
                ("EANGLE", 460),
                ("EXSHIFT", 464),
                ("EYSHIFT", 468),
                ("CMTOTVAR", 472),
                ("INFORMAT", 476),
                ("RESOLX", PHYSICAL_SIZE_X_OFFSET),
                ("RESOLY", PHYSICAL_SIZE_Y_OFFSET),
                ("RESOLZ", PHYSICAL_SIZE_Z_OFFSET),
            ] {
                meta_map.insert(
                    key.into(),
                    MetadataValue::Float(r_f32_le(&rec, offset).into()),
                );
            }
        }

        self.meta = Some(ImageMetadata {
            size_x,
            size_y,
            size_z: num_images,
            size_c: 1,
            size_t: 1,
            pixel_type,
            bits_per_pixel: (bpp).into(),
            image_count: num_images,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: true,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: meta_map,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        });
        self.pixels = Some(pixels);
        self.image_name = last_name;
        self.physical_size_x = physical_size_x;
        self.physical_size_y = physical_size_y;
        self.physical_size_z = physical_size_z;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.pixels = None;
        self.meta = None;
        self.image_name = None;
        self.physical_size_x = None;
        self.physical_size_y = None;
        self.physical_size_z = None;
        Ok(())
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.metadata_options = options;
    }
    fn series_count(&self) -> usize {
        usize::from(self.meta.is_some())
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if self.meta.is_none() {
            return Err(BioFormatsError::NotInitialized);
        }
        if s != 0 {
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
        self.open_bytes_region(plane_index, 0, 0, meta.size_x, meta.size_y)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let f = self
            .pixels
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        read_scalar_region(f, "IMAGIC", 0, meta, plane_index, (x, y, w, h))
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.meta.as_ref()?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        if let Some(img) = ome.images.first_mut() {
            img.name = self.image_name.clone();
            if self.metadata_options.level != MetadataLevel::Minimal {
                img.physical_size_x = self.physical_size_x;
                img.physical_size_y = self.physical_size_y;
                img.physical_size_z = self.physical_size_z;
            }
        }
        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_imagic_base(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "bioformats_rs_imagic_{}_{}",
            std::process::id(),
            name
        ))
    }

    fn write_imagic_pair(base: &Path) {
        let hed = base.with_extension("hed");
        let img = base.with_extension("img");
        let mut rec = vec![0u8; HDR_RECORD_BYTES];
        rec[48..52].copy_from_slice(&2i32.to_le_bytes());
        rec[52..56].copy_from_slice(&2i32.to_le_bytes());
        rec[56..60].copy_from_slice(b"PACK");
        let name = b"imagic test";
        rec[IMAGE_NAME_OFFSET as usize..IMAGE_NAME_OFFSET as usize + name.len()]
            .copy_from_slice(name);
        rec[PHYSICAL_SIZE_X_OFFSET..PHYSICAL_SIZE_X_OFFSET + 4]
            .copy_from_slice(&10_000f32.to_le_bytes());
        rec[PHYSICAL_SIZE_Y_OFFSET..PHYSICAL_SIZE_Y_OFFSET + 4]
            .copy_from_slice(&20_000f32.to_le_bytes());
        rec[PHYSICAL_SIZE_Z_OFFSET..PHYSICAL_SIZE_Z_OFFSET + 4]
            .copy_from_slice(&30_000f32.to_le_bytes());
        std::fs::write(hed, rec).unwrap();
        std::fs::write(img, [1u8, 2, 3, 4]).unwrap();
    }

    #[test]
    fn imagic_minimal_metadata_skips_physical_sizes_like_java() {
        let base = temp_imagic_base("minimal");
        write_imagic_pair(&base);
        let hed = base.with_extension("hed");
        let img = base.with_extension("img");

        let mut reader = ImagicReader::new();
        reader.set_metadata_options(MetadataOptions {
            level: MetadataLevel::Minimal,
            original_metadata: true,
        });
        reader.set_id(&hed).unwrap();

        let meta = reader.metadata();
        assert_eq!((meta.size_x, meta.size_y, meta.size_z), (2, 2, 1));
        assert_eq!(meta.pixel_type, PixelType::Uint8);
        assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 2).unwrap(), vec![2, 4]);

        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(image.name.as_deref(), Some("imagic test"));
        assert_eq!(image.physical_size_x, None);
        assert_eq!(image.physical_size_y, None);
        assert_eq!(image.physical_size_z, None);

        let _ = std::fs::remove_file(hed);
        let _ = std::fs::remove_file(img);
    }

    #[test]
    fn imagic_calibration_follows_active_count_and_uppercase_pair_crops() {
        let base = temp_imagic_base("upper");
        let hed = base.with_extension("HED");
        let img = base.with_extension("IMG");
        let mut rec = [0u8; 1024];
        rec[48..52].copy_from_slice(&2i32.to_le_bytes());
        rec[52..56].copy_from_slice(&2i32.to_le_bytes());
        rec[56..60].copy_from_slice(b"PACK");
        rec[484..488].copy_from_slice(&17i32.to_le_bytes());
        rec[488..492].copy_from_slice(&10000f32.to_le_bytes());
        rec[492..496].copy_from_slice(&20000f32.to_le_bytes());
        rec[496..500].copy_from_slice(&30000f32.to_le_bytes());
        std::fs::write(&hed, rec.repeat(2)).unwrap();
        std::fs::write(&img, [1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let mut reader = ImagicReader::new();
        assert!(reader.is_this_type_by_name(&img));
        reader.set_id(&img).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(
            (
                image.physical_size_x,
                image.physical_size_y,
                image.physical_size_z
            ),
            (Some(1.), Some(2.), Some(3.))
        );
        assert!(matches!(
            reader.metadata().series_metadata.get("NIACTIVE"),
            Some(MetadataValue::Int(17))
        ));
        assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(), [6, 8]);
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4]);
        reader.close().unwrap();
        let _ = std::fs::remove_file(hed);
        let _ = std::fs::remove_file(img);
    }
}
