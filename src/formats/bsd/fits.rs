//! FITS (Flexible Image Transport System) reader and writer.
//!
//! Supports primary image HDUs and the first IMAGE extension after an empty
//! primary HDU. No tile compression yet.

use crate::common::io::InputFile;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::io::read_scalar_region;
use crate::common::metadata::{DimensionOrder, ImageMetadata, MetadataValue};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::writer::FormatWriter;

const BLOCK: usize = 2880;
const RECORD: usize = 80;

fn read_keyword(record: &[u8]) -> (&str, Option<&str>) {
    let key = std::str::from_utf8(&record[..8]).unwrap_or("").trim_end();
    if record.len() > 9 && record[8] == b'=' {
        let raw = std::str::from_utf8(&record[9..]).unwrap_or("");
        // A slash starts a comment only outside quoted FITS strings.
        let mut quoted = false;
        let val = raw
            .split(|c| {
                if c == '\'' {
                    quoted = !quoted;
                }
                c == '/' && !quoted
            })
            .next()
            .unwrap_or("")
            .trim();
        (key, Some(val))
    } else {
        (key, None)
    }
}

fn parse_int_value(s: &str) -> Option<i64> {
    let s = s.split('/').next().unwrap_or(s).trim();
    s.trim_matches('\'').trim().parse().ok()
}

fn pixel_type_from_bitpix(bitpix: i64) -> Result<PixelType> {
    match bitpix {
        8 => Ok(PixelType::Uint8),
        16 | -16 => Ok(PixelType::Int16),
        32 => Ok(PixelType::Int32),
        -32 => Ok(PixelType::Float32),
        -64 => Ok(PixelType::Float64),
        64 => Err(BioFormatsError::UnsupportedFormat(
            "FITS signed 64-bit integer samples cannot be represented".into(),
        )),
        _ => Err(BioFormatsError::Format(format!(
            "Unsupported byte depth: {}",
            bitpix.unsigned_abs() / 8
        ))),
    }
}

#[derive(Debug)]
struct FitsHdu {
    bitpix: i64,
    dims: Vec<u32>,
    data_offset: u64,
    series_metadata: HashMap<String, MetadataValue>,
}

fn read_hdu(f: &mut InputFile) -> Result<FitsHdu> {
    let bad = |key: &str| BioFormatsError::Format(format!("FITS: invalid {key}"));
    let mut series_metadata = HashMap::new();
    let mut primary = true;
    loop {
        let mut bitpix = None;
        let mut dims = Vec::new();
        let mut image = primary;
        let mut pcount = 0u64;
        let mut gcount = 1u64;
        let mut block = [0; BLOCK];
        'header: loop {
            f.read_exact(&mut block)?;
            for rec in block.as_chunks::<RECORD>().0 {
                let (key, val) = read_keyword(rec);
                let integer = || val.and_then(parse_int_value).ok_or_else(|| bad(key));
                match key {
                    "END" => break 'header,
                    "XTENSION" => {
                        image = val.is_some_and(|v| v.trim_matches('\'').trim() == "IMAGE")
                    }
                    "BITPIX" => bitpix = Some(integer()?),
                    "NAXIS" => {
                        let count = integer()?;
                        if !(0..=999).contains(&count) {
                            return Err(bad(key));
                        }
                        dims = vec![None; count as usize];
                    }
                    k if k.starts_with("NAXIS") => {
                        let axis = k[5..]
                            .parse::<usize>()
                            .ok()
                            .and_then(|i| i.checked_sub(1))
                            .and_then(|i| dims.get_mut(i))
                            .ok_or_else(|| bad(&format!("NAXIS keyword {k:?}")))?;
                        *axis = Some(u32::try_from(integer()?).map_err(|_| bad(key))?);
                    }
                    "PCOUNT" => pcount = u64::try_from(integer()?).map_err(|_| bad(key))?,
                    "GCOUNT" => gcount = u64::try_from(integer()?).map_err(|_| bad(key))?,
                    "GROUPS" if val == Some("T") => {
                        return Err(BioFormatsError::UnsupportedFormat(
                            "FITS random groups".into(),
                        ))
                    }
                    _ => {}
                }
                if let Some(value) = val {
                    series_metadata
                        .insert(key.to_string(), MetadataValue::String(value.to_string()));
                }
            }
        }
        let bitpix = bitpix.ok_or_else(|| bad("BITPIX"))?;
        let dims = dims
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("NAXIS dimensions"))?;
        let data_offset = f.stream_position()?;
        if image && !dims.is_empty() && !dims.contains(&0) {
            return Ok(FitsHdu {
                bitpix,
                dims,
                data_offset,
                series_metadata,
            });
        }
        // Skip the complete padded data unit, including a binary table's heap.
        let count = dims
            .iter()
            .try_fold(u64::from(!dims.is_empty()), |n, &v| n.checked_mul(v.into()));
        let block_bytes = BLOCK as u64;
        let next = count
            .and_then(|n| n.checked_add(pcount))
            .and_then(|n| n.checked_mul(gcount))
            .and_then(|n| n.checked_mul(bitpix.unsigned_abs() / 8))
            .and_then(|n| n.div_ceil(block_bytes).checked_mul(block_bytes))
            .and_then(|n| data_offset.checked_add(n))
            .ok_or_else(|| bad("HDU size"))?;
        if next >= f.len()? {
            return Err(BioFormatsError::Format(
                "FITS file contains no image HDU".into(),
            ));
        }
        f.seek(SeekFrom::Start(next))?;
        primary = false;
    }
}

fn bitpix_from_pixel_type(pt: PixelType) -> i64 {
    match pt {
        PixelType::Uint8 => 8,
        PixelType::Int16 | PixelType::Uint16 => 16,
        PixelType::Int32 | PixelType::Uint32 => 32,
        PixelType::Float32 => -32,
        PixelType::Float64 => -64,
        PixelType::Int8 => 8,
        PixelType::Bit => 8,
    }
}

fn fits_series_from_hdu(hdu: FitsHdu) -> Result<FitsSeries> {
    // Java FitsReader keeps the raw on-disk pixel type (no BZERO/BSCALE
    // rescaling) and treats the data as big-endian.
    let pixel_type = pixel_type_from_bitpix(hdu.bitpix)?;
    let size_x = hdu.dims[0];
    let size_y = hdu.dims.get(1).copied().unwrap_or(1);
    // Higher FITS axes have no prescribed channel/time interpretation.
    // Preserve their physical order as a stack and retain NAXISn in metadata.
    let size_z = hdu
        .dims
        .iter()
        .skip(2)
        .try_fold(1u32, |n, &v| n.checked_mul(v))
        .ok_or_else(|| BioFormatsError::Format("FITS plane count overflow".into()))?;
    Ok(FitsSeries {
        metadata: ImageMetadata {
            size_x,
            size_y,
            size_z,
            size_c: 1,
            size_t: 1,
            pixel_type,
            bits_per_pixel: (pixel_type.bytes_per_sample() * 8) as u16,
            image_count: size_z,
            dimension_order: DimensionOrder::XYZCT,
            is_rgb: false,
            is_interleaved: false,
            is_indexed: false,
            is_little_endian: false, // FITS is big-endian per spec
            resolution_count: 1,
            thumbnail: false,
            false_color: false,
            series_metadata: hdu.series_metadata,
            lookup_table: None,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        },
        data_offset: hdu.data_offset,
    })
}

// ---- reader -----------------------------------------------------------------

pub struct FitsReader {
    file: Option<InputFile>,
    path: Option<PathBuf>,
    series: Vec<FitsSeries>,
    current_series: usize,
}

#[derive(Debug)]
struct FitsSeries {
    metadata: ImageMetadata,
    data_offset: u64,
}

impl FitsReader {
    pub fn new() -> Self {
        FitsReader {
            file: None,
            path: None,
            series: Vec::new(),
            current_series: 0,
        }
    }
}

impl Default for FitsReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for FitsReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "fits" | "fts"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        header.starts_with(b"SIMPLE  =") || header.starts_with(b"SIMPLE  ")
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut f = InputFile::open(path)?;
        let mut first_record = [0u8; RECORD];
        f.read_exact(&mut first_record)?;
        if read_keyword(&first_record).0 != "SIMPLE" {
            return Err(BioFormatsError::Format("Unsupported FITS file.".into()));
        }
        f.rewind()?;
        let mut series = fits_series_from_hdu(read_hdu(&mut f)?)?;
        let meta = &mut series.metadata;
        let plane_size = (u64::from(meta.size_x) * u64::from(meta.size_y))
            .checked_mul(meta.pixel_type.bytes_per_sample() as u64)
            .ok_or_else(|| BioFormatsError::Format("FITS plane size overflow".into()))?;
        let available = (f.len()? - series.data_offset) / plane_size;
        if available == 0 {
            return Err(BioFormatsError::Format(
                "FITS contains no complete plane".into(),
            ));
        }
        meta.size_z = available.min(u64::from(meta.size_z)) as u32;
        meta.image_count = meta.size_z;
        self.series.push(series);
        self.file = Some(f);
        self.current_series = 0;
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.file = None;
        self.path = None;
        self.series.clear();
        self.current_series = 0;
        Ok(())
    }
    fn series_count(&self) -> usize {
        self.series.len().max(1)
    }
    fn set_series(&mut self, s: usize) -> Result<()> {
        if s >= self.series_count() || self.series.is_empty() {
            Err(BioFormatsError::SeriesOutOfRange(s))
        } else {
            self.current_series = s;
            Ok(())
        }
    }
    fn series(&self) -> usize {
        self.current_series
    }
    fn metadata(&self) -> &ImageMetadata {
        self.series
            .get(self.current_series)
            .map(|series| &series.metadata)
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = self.metadata();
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
        let series = self
            .series
            .get(self.current_series)
            .ok_or(BioFormatsError::NotInitialized)?;
        let f = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        read_scalar_region(
            f,
            "FITS",
            series.data_offset,
            &series.metadata,
            plane_index,
            (x, y, w, h),
        )
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        let meta = &self
            .series
            .get(self.current_series)
            .ok_or(BioFormatsError::NotInitialized)?
            .metadata;
        let (tw, th) = (meta.size_x.min(256), meta.size_y.min(256));
        let (tx, ty) = ((meta.size_x - tw) / 2, (meta.size_y - th) / 2);
        self.open_bytes_region(plane_index, tx, ty, tw, th)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        let meta = self.series.get(self.current_series).map(|s| &s.metadata)?;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        // FitsReader does not call setImageName, so Java falls back to the
        // current file's basename (with extension).
        if let (Some(path), Some(img)) = (self.path.as_ref(), ome.images.get_mut(0)) {
            img.name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        }
        Some(ome)
    }
}

// ---- writer -----------------------------------------------------------------

pub struct FitsWriter {
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
    planes: Vec<Vec<u8>>,
}

impl FitsWriter {
    pub fn new() -> Self {
        FitsWriter {
            path: None,
            meta: None,
            planes: Vec::new(),
        }
    }
}

impl Default for FitsWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn fits_record(key: &str, value: &str) -> [u8; 80] {
    let mut rec = [b' '; 80];
    let k = key.as_bytes();
    let klen = k.len().min(8);
    rec[..klen].copy_from_slice(&k[..klen]);
    rec[8] = b'=';
    let vbytes = value.as_bytes();
    let vlen = vbytes.len().min(70);
    rec[10..10 + vlen].copy_from_slice(&vbytes[..vlen]);
    rec
}

fn fits_comment(text: &str) -> [u8; 80] {
    let mut rec = [b' '; 80];
    let t = text.as_bytes();
    let tlen = t.len().min(80);
    rec[..tlen].copy_from_slice(&t[..tlen]);
    rec
}

fn bytes_as_big_endian(meta: &ImageMetadata, data: &[u8]) -> Vec<u8> {
    let bps = meta.pixel_type.bytes_per_sample();
    if !meta.is_little_endian || bps <= 1 {
        return data.to_vec();
    }
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(bps) {
        chunk.reverse();
    }
    out
}

impl FormatWriter for FitsWriter {
    fn is_this_type(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| matches!(e.to_ascii_lowercase().as_str(), "fits" | "fit" | "fts"))
            .unwrap_or(false)
    }

    fn set_metadata(&mut self, meta: &ImageMetadata) -> Result<()> {
        if meta.size_c.max(1) > 1 || meta.size_t.max(1) > 1 {
            return Err(BioFormatsError::UnsupportedFormat(
                "FITS writer does not preserve C/T axes; write Z stacks only".into(),
            ));
        }
        self.meta = Some(meta.clone());
        Ok(())
    }
    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.meta
            .as_ref()
            .ok_or_else(|| BioFormatsError::Format("set_metadata first".into()))?;
        self.path = Some(path.to_path_buf());
        self.planes.clear();
        Ok(())
    }
    fn save_bytes(&mut self, plane_index: u32, data: &[u8]) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_next_plane(
            "FITS",
            meta,
            self.planes.len(),
            plane_index,
            data.len(),
        )?;
        self.planes.push(bytes_as_big_endian(meta, data));
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let _path = self.path.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        crate::formats::stack_writer::validate_complete("FITS", meta, self.planes.len())?;
        let meta = self.meta.take().ok_or(BioFormatsError::NotInitialized)?;
        let path = self.path.take().ok_or(BioFormatsError::NotInitialized)?;
        let f = File::create(&path).map_err(BioFormatsError::Io)?;
        let mut w = BufWriter::new(f);

        let bitpix = bitpix_from_pixel_type(meta.pixel_type);
        let nz = self.planes.len() as i64;
        let naxis = if nz > 1 { 3 } else { 2 };

        let mut records: Vec<[u8; 80]> = Vec::new();
        records.push(fits_record("SIMPLE", "                   T"));
        records.push(fits_record("BITPIX", &format!("{:20}", bitpix)));
        records.push(fits_record("NAXIS", &format!("{:20}", naxis)));
        records.push(fits_record("NAXIS1", &format!("{:20}", meta.size_x)));
        records.push(fits_record("NAXIS2", &format!("{:20}", meta.size_y)));
        if nz > 1 {
            records.push(fits_record("NAXIS3", &format!("{:20}", nz)));
        }
        records.push(fits_comment("END"));

        // Pad header to multiple of 2880 bytes
        while records.len() % 36 != 0 {
            records.push([b' '; 80]);
        }

        for rec in &records {
            w.write_all(rec).map_err(BioFormatsError::Io)?;
        }

        // Write pixel data; FITS is big-endian.
        for plane in &self.planes {
            w.write_all(plane).map_err(BioFormatsError::Io)?;
        }

        // Pad data to 2880-byte boundary
        let data_bytes = self.planes.iter().map(|p| p.len()).sum::<usize>();
        let pad = (BLOCK - (data_bytes % BLOCK)) % BLOCK;
        w.write_all(&vec![0u8; pad]).map_err(BioFormatsError::Io)?;
        w.flush().map_err(BioFormatsError::Io)?;
        self.planes.clear();
        Ok(())
    }

    fn can_do_stacks(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_fits_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "bioformats_fits_{}_{}.fits",
            name,
            std::process::id()
        ))
    }

    fn padded_block(mut bytes: Vec<u8>) -> Vec<u8> {
        let pad = (BLOCK - (bytes.len() % BLOCK)) % BLOCK;
        bytes.extend(std::iter::repeat_n(0, pad));
        bytes
    }

    fn header(mut records: Vec<[u8; RECORD]>) -> Vec<u8> {
        records.push(fits_comment("END"));
        let mut bytes = Vec::new();
        for record in records {
            bytes.extend_from_slice(&record);
        }
        padded_block(bytes)
    }

    fn image_extension_hdu(
        bitpix: i64,
        dims: &[u32],
        extra: &[(&str, &str)],
        data: &[u8],
    ) -> Vec<u8> {
        let mut records = vec![
            fits_record("XTENSION", "'IMAGE   '"),
            fits_record("BITPIX", &format!("{:20}", bitpix)),
            fits_record("NAXIS", &format!("{:20}", dims.len())),
        ];
        for (i, dim) in dims.iter().enumerate() {
            records.push(fits_record(
                &format!("NAXIS{}", i + 1),
                &format!("{:20}", dim),
            ));
        }
        for (key, value) in extra {
            records.push(fits_record(key, value));
        }

        let mut bytes = header(records);
        bytes.extend_from_slice(&padded_block(data.to_vec()));
        bytes
    }

    #[test]
    fn fits_primary_stack_preserves_raw_big_endian_samples() {
        let path = temp_fits_path("extension_series");
        // Java FitsReader reads ONLY the primary HDU. A 16-bit, big-endian,
        // 2-plane primary image must be exposed as a single series whose raw
        // big-endian bytes are returned unmodified (no BZERO/BSCALE rescale,
        // no byte-swap).
        let mut bytes = header(vec![
            fits_record("SIMPLE", "                   T"),
            fits_record("BITPIX", "                  16"),
            fits_record("NAXIS", "                   3"),
            fits_record("NAXIS1", "                   2"),
            fits_record("NAXIS2", "                   1"),
            fits_record("NAXIS3", "                   2"),
            fits_record("BZERO", "             32768.0"),
            fits_record("BSCALE", "                 1.0"),
        ]);
        bytes.extend_from_slice(&padded_block(vec![
            0x80, 0x00, 0xff, 0xff, // plane 0: big-endian -32768, -1
            0x00, 0x00, 0x7f, 0xff, // plane 1: big-endian 0, 32767
        ]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        reader.set_id(&path).expect("open FITS");
        // Only the primary HDU is exposed.
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_z, 2);
        assert_eq!(reader.metadata().image_count, 2);
        // BITPIX 16 → signed Int16, big-endian, raw.
        assert_eq!(reader.metadata().pixel_type, PixelType::Int16);
        assert!(!reader.metadata().is_little_endian);
        // Raw big-endian bytes are returned unchanged.
        assert_eq!(
            reader.open_bytes(0).expect("plane 0"),
            vec![0x80, 0x00, 0xff, 0xff]
        );
        assert_eq!(
            reader.open_bytes(1).expect("plane 1"),
            vec![0x00, 0x00, 0x7f, 0xff]
        );
        assert!(matches!(
            reader.open_bytes(2),
            Err(BioFormatsError::PlaneOutOfRange(2))
        ));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_only_primary_hdu_is_read() {
        // Java reads only the primary HDU; any image extension is ignored.
        let path = temp_fits_path("primary_only");
        let mut bytes = header(vec![
            fits_record("SIMPLE", "                   T"),
            fits_record("BITPIX", "                   8"),
            fits_record("NAXIS", "                   2"),
            fits_record("NAXIS1", "                   1"),
            fits_record("NAXIS2", "                   2"),
        ]);
        bytes.extend_from_slice(&padded_block(vec![9, 10]));
        bytes.extend_from_slice(&image_extension_hdu(8, &[1, 1], &[], &[42]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        reader.set_id(&path).expect("open FITS");
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.open_bytes(0).expect("primary plane"), vec![9, 10]);
        assert!(reader.set_series(1).is_err());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_empty_primary_reads_first_image_extension_like_java() {
        let path = temp_fits_path("empty_primary_extension");
        let mut bytes = header(vec![
            fits_record("SIMPLE", "                   T"),
            fits_record("BITPIX", "                   8"),
            fits_record("NAXIS", "                   0"),
        ]);
        bytes.extend_from_slice(&image_extension_hdu(8, &[2, 1], &[], &[11, 12]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        reader.set_id(&path).expect("open FITS extension image");
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.metadata().size_x, 2);
        assert_eq!(reader.metadata().size_y, 1);
        assert_eq!(reader.metadata().size_z, 1);
        assert_eq!(reader.open_bytes(0).expect("extension plane"), vec![11, 12]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_rejects_malformed_naxis_keyword() {
        let path = temp_fits_path("bad_naxis_keyword");
        let mut bytes = header(vec![
            fits_record("SIMPLE", "                   T"),
            fits_record("BITPIX", "                   8"),
            fits_record("NAXIS", "                   2"),
            fits_record("NAXISX", "                   1"),
            fits_record("NAXIS2", "                   1"),
        ]);
        bytes.extend_from_slice(&padded_block(vec![42]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        let err = reader.set_id(&path).unwrap_err();
        assert!(
            err.to_string().contains("invalid NAXIS keyword"),
            "unexpected FITS error: {err}"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_rejects_missing_simple_primary_record_like_java() {
        let path = temp_fits_path("missing_simple");
        let mut bytes = header(vec![
            fits_record("XTENSION", "'IMAGE   '"),
            fits_record("BITPIX", "                   8"),
            fits_record("NAXIS", "                   2"),
            fits_record("NAXIS1", "                   1"),
            fits_record("NAXIS2", "                   1"),
        ]);
        bytes.extend_from_slice(&padded_block(vec![42]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        let err = reader.set_id(&path).unwrap_err();
        assert!(
            err.to_string().contains("Unsupported FITS file"),
            "unexpected FITS error: {err}"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_negative_sixteen_bitpix_maps_to_int16_like_java() {
        let path = temp_fits_path("negative_16_bitpix");
        let mut bytes = header(vec![
            fits_record("SIMPLE", "                   T"),
            fits_record("BITPIX", "                 -16"),
            fits_record("NAXIS", "                   2"),
            fits_record("NAXIS1", "                   1"),
            fits_record("NAXIS2", "                   1"),
        ]);
        bytes.extend_from_slice(&padded_block(vec![0x12, 0x34]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        reader.set_id(&path).expect("open FITS");
        assert_eq!(reader.metadata().pixel_type, PixelType::Int16);
        assert_eq!(reader.open_bytes(0).expect("plane"), vec![0x12, 0x34]);

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_rejects_unsupported_bitpix_like_java() {
        let path = temp_fits_path("unsupported_bitpix");
        let mut bytes = header(vec![
            fits_record("SIMPLE", "                   T"),
            fits_record("BITPIX", "                  24"),
            fits_record("NAXIS", "                   2"),
            fits_record("NAXIS1", "                   1"),
            fits_record("NAXIS2", "                   1"),
        ]);
        bytes.extend_from_slice(&padded_block(vec![1, 2, 3]));
        std::fs::write(&path, bytes).expect("write synthetic FITS");

        let mut reader = FitsReader::new();
        let err = reader.set_id(&path).unwrap_err();
        assert!(
            err.to_string().contains("Unsupported byte depth: 3"),
            "unexpected FITS error: {err}"
        );

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_reader_name_suffixes_match_java() {
        // Java FitsReader registers only "fits" and "fts".
        let reader = FitsReader::new();
        assert!(reader.is_this_type_by_name(Path::new("sample.fits")));
        assert!(reader.is_this_type_by_name(Path::new("sample.fts")));
        assert!(!reader.is_this_type_by_name(Path::new("sample.fit")));
    }

    #[test]
    fn fits_skips_table_heap_and_crops_higher_axes() {
        let path = temp_fits_path("table");
        let mut bytes = header(vec![
            fits_record("SIMPLE", "T"),
            fits_record("BITPIX", "8"),
            fits_record("NAXIS", "0"),
        ]);
        bytes.extend(header(vec![
            fits_record("XTENSION", "'BINTABLE'"),
            fits_record("BITPIX", "8"),
            fits_record("NAXIS", "2"),
            fits_record("NAXIS1", "32"),
            fits_record("NAXIS2", "90"),
            fits_record("PCOUNT", "1"),
        ]));
        bytes.extend(padded_block(vec![77; BLOCK + 1]));
        bytes.extend(image_extension_hdu(
            8,
            &[2, 2, 1, 2],
            &[("OBJECT", "'A/B' / comment")],
            &[32, 2, 3, 4, 5, 6, 7, 8],
        ));
        std::fs::write(&path, bytes).unwrap();
        let mut reader = FitsReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 2);
        assert!(
            matches!(reader.metadata().series_metadata.get("OBJECT"),Some(MetadataValue::String(v)) if v=="'A/B'")
        );
        assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(), [6, 8]);
        assert_eq!(reader.open_bytes(0).unwrap(), [32, 2, 3, 4]);
        assert!(reader.open_bytes_region(0, 2, 0, 1, 1).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fits_rejects_integer64_and_incomplete_headers_without_stale_pixels() {
        let path = temp_fits_path("incomplete");
        let mut reader = FitsReader::new();
        for bits in [8, 64, -64] {
            let mut bytes = header(vec![
                fits_record("SIMPLE", "T"),
                fits_record("BITPIX", &bits.to_string()),
                fits_record("NAXIS", "1"),
                fits_record("NAXIS1", "1"),
            ]);
            bytes.extend([0; 8]);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(reader.set_id(&path).is_ok(), bits != 64);
            assert_eq!(reader.open_bytes(0).is_ok(), bits != 64);
        }
        let mut bytes = vec![b' '; BLOCK + 3];
        bytes[..RECORD].copy_from_slice(&fits_record("SIMPLE", "T"));
        std::fs::write(&path, bytes).unwrap();
        assert!(reader.set_id(&path).is_err());
        assert!(reader.open_bytes(0).is_err());
        let _ = std::fs::remove_file(path);
    }
}
