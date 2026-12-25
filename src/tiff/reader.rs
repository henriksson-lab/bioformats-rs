use crate::common::io::InputFile as File;
use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::common::compressed::{
    mode_allowed, CompressedBytes, CompressedExtractionConstraint, CompressedExtractionSupport,
    CompressedLevelInfo, CompressedTile, CompressedTileMode, Jpeg2000Container, JpegColorSpace,
    JpegSubsampling, LossyCodec,
};
use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{DimensionOrder, ImageMetadata};
use crate::common::path::confined_join;
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader as _;

use super::compression::{decompress_with_jpeg2000_reduce, merge_jpeg_tables, JpegColor};
use super::ifd::{tag, Compression, Ifd, IfdValue, Photometric};
use super::jpeg_restart;
use super::nikon::NikonCompressionOptions;
use super::parser::TiffParser;

// A ColorMap is needed only for series metadata and explicit LUT requests.
// Decoding a crop or checking an IFD layout must not copy all 65,536 entries.
fn ifd_palette(ifd: &Ifd) -> Option<crate::LookupTable> {
    if ifd.photometric() != Photometric::Palette {
        return None;
    }
    let converted;
    let values: &[u16] = match ifd.get(tag::COLOR_MAP)? {
        IfdValue::Short(v) => v,
        IfdValue::SharedShort(v) => v,
        other => {
            converted = other.as_vec_u16();
            &converted
        }
    };
    let n = values.len() / 3;
    Some(crate::LookupTable {
        red: values[..n].to_vec(),
        green: values[n..2 * n].to_vec(),
        blue: values[2 * n..].to_vec(),
    })
}

/// Internal per-IFD derived image info.
#[derive(Debug, Clone)]
struct IfdInfo {
    width: u32,
    height: u32,
    samples_per_pixel: u16,
    bits_per_sample: u16,
    sample_format: u16,
    pixel_type: crate::common::pixel_type::PixelType,
    compression: super::ifd::Compression,
    photometric: Photometric,
    planar_config: u16,
    predictor: u16,
    fill_order: u16,
    t4_options: u32,
    is_tiled: bool,
    tile_width: u32,
    tile_height: u32,
    rows_per_strip: u32,
    /// Whether the RowsPerStrip tag was actually present in the IFD. When absent,
    /// `rows_per_strip` is synthesized as `height`. Java's getStripByteCounts
    /// (IFD.java:870-877) doubles LZW strip byte counts when the tag is absent, so
    /// the raw presence must be tracked separately from the synthesized value.
    rows_per_strip_present: bool,
    strip_offsets: Vec<u64>,
    strip_byte_counts: Vec<u64>,
    contiguous_strip_end: Option<u64>,
    tile_offsets: Vec<u64>,
    tile_byte_counts: Vec<u64>,
    jpeg_tables: Option<Vec<u8>>,
    ycbcr_subsampling: (u16, u16),
    ycbcr_coefficients: (f32, f32, f32),
    ycbcr_reference_black_white: Option<[f32; 6]>,
    nikon_compression_options: Option<NikonCompressionOptions>,
    jpeg2000_reduce: u32,
    /// Hamamatsu NDPI restart-marker offsets (relative to the strip start) for a
    /// single-strip JPEG level. Built from tag 65426 (low 32 bits) + 65432 (high
    /// 32 bits). When present, a giant single-strip JPEG (whole-slide level 0,
    /// stored as one >4 GB strip) can be windowed without scanning the strip:
    /// `markers[k]` is the byte offset just after the k-th `RSTn` marker, and
    /// `markers[0]` is the scan start. See `jpeg_restart::decode_rows_ndpi`.
    ndpi_restart_markers: Option<Vec<u64>>,
    // The active physical layout owns only this strip's index. Cache the
    // absence of restarts too, so subsequent crops skip the probe.
    jpeg_index: std::sync::OnceLock<Option<Arc<jpeg_restart::JpegRestartIndex>>>,
}

impl IfdInfo {
    // JPEG 2000 has already sign-extended its signed samples. The other
    // decoders preserve the original sign bit, even in a wider container.
    fn sample_precision(&self) -> u16 {
        if self.compression == Compression::Jpeg2000 && self.sample_format == 2 {
            self.decoded_bits()
        } else {
            self.bits_per_sample
        }
    }

    // Both JPEG 2000 and high-precision JPEG return unpacked samples.
    // The stored precision still determines the photometric inversion range.
    fn decoded_bits(&self) -> u16 {
        if self.compression == Compression::Jpeg2000 && self.sample_format != 3 {
            (self.pixel_type.bytes_per_sample() * 8) as u16
        } else if matches!(self.compression, Compression::Jpeg | Compression::JpegNew)
            && (9..=16).contains(&self.bits_per_sample)
        {
            16
        } else {
            self.bits_per_sample
        }
    }
}

#[derive(Debug, Clone)]
struct OmeTiffImage {
    xml_index: usize,
    size_x: u32,
    size_y: u32,
    size_z: u32,
    size_c: u32,
    effective_c: u32,
    size_t: u32,
    pixel_type: PixelType,
    bits_per_pixel: u8,
    /// SamplesPerPixel from the first `<Channel>`, used by Java
    /// OMETiffReader.initFile:1212 to compute `rgb`.
    samples_per_pixel: u32,
    dimension_order: DimensionOrder,
    tiff_data: Vec<OmeTiffData>,
}

#[derive(Debug, Clone)]
struct OmeTiffData {
    ifd: usize,
    plane_count: Option<usize>,
    first_z: u32,
    first_c: u32,
    first_t: u32,
    /// FileName from a nested `<UUID FileName="...">`, if any. When present the
    /// plane's pixels live in a companion TIFF rather than the current file.
    filename: Option<String>,
    /// Text content of the nested `<UUID>` element, used for Java-compatible
    /// missing companion diagnostics.
    uuid: Option<String>,
}

/// A logical plane whose pixels live in a companion TIFF file, mirroring the
/// `planes[no].id` / `planes[no].reader` mapping in Java's `OMETiffReader`.
#[derive(Debug, Clone)]
struct ExternalPlane {
    /// Absolute path to the companion TIFF.
    path: PathBuf,
    /// IFD index within that companion TIFF.
    ifd: usize,
    sub_offset: Option<u64>,
}

/// Adapter for Java `RandomAccessInputStream`, whose handle is either a file
/// or an in-memory `ByteArrayHandle` (Java readers map embedded TIFF streams,
/// e.g. OLE2 entries, with `Location.mapFile(id, new ByteArrayHandle(bytes))`
/// or `new RandomAccessInputStream(bytes)`).
enum TiffStream {
    File(BufReader<File>),
    Bytes(std::io::Cursor<Vec<u8>>),
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek + ?Sized> ReadSeek for T {}

impl TiffStream {
    /// Java `RandomAccessInputStream.length()`.
    fn length(&self) -> Result<u64> {
        Ok(match self {
            TiffStream::File(r) => r.get_ref().len()?,
            TiffStream::Bytes(c) => c.get_ref().len() as u64,
        })
    }

    fn is_mapped(&self) -> bool {
        matches!(self, TiffStream::Bytes(_))
    }

    /// Bytes read ahead but not yet consumed (always empty for memory).
    fn buffer(&self) -> &[u8] {
        match self {
            TiffStream::File(r) => r.buffer(),
            TiffStream::Bytes(_) => &[],
        }
    }

    /// Unbuffered access for large sparse reads.
    fn get_mut(&mut self) -> &mut dyn ReadSeek {
        match self {
            TiffStream::File(r) => r.get_mut(),
            TiffStream::Bytes(c) => c,
        }
    }
}

impl Read for TiffStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            TiffStream::File(r) => r.read(buf),
            TiffStream::Bytes(c) => c.read(buf),
        }
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        match self {
            TiffStream::File(r) => r.read_exact(buf),
            TiffStream::Bytes(c) => c.read_exact(buf),
        }
    }
}

impl Seek for TiffStream {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        match self {
            TiffStream::File(r) => r.seek(pos),
            TiffStream::Bytes(c) => c.seek(pos),
        }
    }

    fn stream_position(&mut self) -> std::io::Result<u64> {
        match self {
            TiffStream::File(r) => r.stream_position(),
            TiffStream::Bytes(c) => c.stream_position(),
        }
    }
}

/// Open TIFF file handle.
struct TiffFile {
    parser: TiffParser<TiffStream>,
    ifds: Vec<Ifd>,
    sub_indices: HashMap<u64, usize>,
    // Validate exported physical ranges without a metadata call per tile.
    range_file_len: Option<u64>,
}

impl TiffFile {
    // Open only the physical chain. Following the companion's embedded OME
    // references here could lead back to the original file.
    fn open_physical(path: &Path) -> Result<Self> {
        let mut parser = TiffParser::new(TiffStream::File(BufReader::new(File::open(path)?)))?;
        let ifds = parser.read_ifds()?;
        Ok(Self {
            parser,
            ifds,
            sub_indices: HashMap::new(),
            range_file_len: None,
        })
    }

    fn physical_index(&mut self, plane: &ExternalPlane) -> Result<usize> {
        let Some(offset) = plane.sub_offset else {
            // Cached SubIFDs are appended after the physical chain. They
            // cannot satisfy a TiffData reference to a missing main IFD.
            if plane.ifd >= self.ifds.len().saturating_sub(self.sub_indices.len()) {
                return Err(BioFormatsError::PlaneOutOfRange(plane.ifd as u32));
            }
            return Ok(plane.ifd);
        };
        if let Some(&idx) = self.sub_indices.get(&offset) {
            return Ok(idx);
        }
        let idx = self.ifds.len();
        self.ifds.push(self.parser.read_sub_ifd(offset)?.0);
        self.sub_indices.insert(offset, idx);
        Ok(idx)
    }
}

// Opening a companion walks its entire physical IFD chain. Keep a pair
// during metadata discovery for alternating channel files, without holding
// a file descriptor for every field in a large plate.
#[derive(Default)]
struct CompanionFiles(Vec<(PathBuf, TiffFile)>);

impl CompanionFiles {
    fn get(&mut self, path: &Path) -> Result<&mut TiffFile> {
        if let Some(i) = self.0.iter().position(|(name, _)| name == path) {
            self.0.swap(i, 0);
        } else {
            if self.0.len() == 2 {
                self.0.pop();
            }
            self.0
                .insert(0, (path.to_owned(), TiffFile::open_physical(path)?));
        }
        Ok(&mut self.0[0].1)
    }
}

/// A TIFF series groups IFDs that belong together (e.g., Z-stack stored as multiple IFDs).
#[derive(Debug, Clone)]
pub struct TiffSeries {
    /// Index in the acquisition XML, retained when levels become series.
    ome_image_index: Option<usize>,
    /// IFD indices belonging to this series (into `TiffFile::ifds`).
    pub ifd_indices: Vec<usize>,
    /// Optional logical plane to IFD mapping for OME-TIFF TiffData.
    pub plane_ifd_indices: Vec<Option<usize>>,
    pub metadata: crate::common::metadata::ImageMetadata,
    /// Sub-resolution pyramid levels. Each entry is a list of IFD indices for
    /// one resolution level (smaller than the main). Level 0 = main (ifd_indices).
    pub sub_resolutions: Vec<Vec<usize>>,
    /// For multi-file OME-TIFF: logical plane -> companion-file pixel source.
    /// Empty when all planes live in the current file. A `Some(_)` entry means
    /// the matching plane's pixels must be read from another file; `None` at a
    /// populated index falls back to `plane_ifd_indices`/`ifd_indices`.
    external_planes: Vec<Option<ExternalPlane>>,
}

// Keep only the active strip. NDPI restart indexes can span millions of
// offsets and must not be reconstructed on every tile request.
struct CachedNdpiStrip {
    key: (usize, usize, u32),
    file: File,
    tiles: jpeg_restart::NdpiTiles,
}

// Keep a small working set across decoded, palette, and compressed reads.
// Large plates can contain thousands of files. Keeping every reader alive
// would retain all their physical IFD chains and open file descriptors.
const MAX_COMPANION_READERS: usize = 8;

#[derive(Default)]
struct CompanionReaders(std::collections::VecDeque<TiffReader>);

impl CompanionReaders {
    fn get(&mut self, path: &Path) -> Result<&mut TiffReader> {
        if let Some(i) = self.0.iter().position(|r| r.path.as_deref() == Some(path)) {
            if i != 0 {
                let reader = self.0.remove(i).unwrap();
                self.0.push_front(reader);
            }
        } else {
            if self.0.len() == MAX_COMPANION_READERS {
                self.0.pop_back();
            }
            let mut reader = TiffReader::new();
            reader.path = Some(path.to_owned());
            reader.file = Some(TiffFile::open_physical(path)?);
            self.0.push_front(reader);
        }
        Ok(&mut self.0[0])
    }
}

pub struct TiffReader {
    // Share one physical layout across repeated crops and compressed tile
    // queries without retaining a second offset table for every plane.
    active_layout: Mutex<Option<(usize, Arc<IfdInfo>)>>,
    ndpi_strip: std::sync::Mutex<Option<CachedNdpiStrip>>,
    file: Option<TiffFile>,
    series: Vec<TiffSeries>,
    // OME-XML describes the whole file. Only vendor wrappers requesting
    // the complete slice need a separately owned String in every series.
    described_series: Option<std::sync::OnceLock<Vec<TiffSeries>>>,
    current_series: usize,
    current_resolution: usize,
    current_public_series: usize,
    flattened_resolutions: bool,
    current_resolution_metadata: Option<ImageMetadata>,
    /// OME-XML embedded in the first IFD's ImageDescription, if present.
    ome_xml: Option<String>,
    /// Path of the file passed to `set_id`, used to resolve OME-TIFF companion
    /// files referenced via `<UUID FileName="...">` relative to its directory.
    path: Option<PathBuf>,
    companion_readers: std::sync::Mutex<CompanionReaders>,
    // The local copy supplies level geometry. Its offsets belong to the companion.
    external_sub_ifds: HashMap<usize, ExternalPlane>,
    /// When set, parse the IFD chain using the Hamamatsu NDPI 64-bit ("fake
    /// BigTIFF") layout instead of standard 32-bit pointers. Enabled by
    /// `NdpiReader` for files >4 GB before `set_id`.
    ndpi_64bit: bool,
    /// Synthetic JPEG-2000 sub-resolution IFD -> OpenJPEG reduce factor.
    synthetic_jpeg2000_ifds: HashMap<usize, u32>,
    /// Java `MinimalTiffReader.noSubresolutions`: PyramidTiff, SVS (and
    /// Mikroscan), Ventana and LeicaSCN build pyramids from physical
    /// directories. Suppresses JPEG 2000 level synthesis.
    no_subresolutions: bool,
    /// Java `MinimalTiffReader.initFile` moves NewSubfileType == 1 main IFDs
    /// into `thumbnailIFDs`, so Java's generic `TiffReader` does not expose
    /// them as series. Vendor subclasses that need them re-read
    /// `tiffParser.getMainIFDs()`; Rust wrappers derive those from this
    /// reader's series, so only the generic TIFF entry points enable this.
    thumbnail_ifds_hidden: bool,
    /// Bytes handed to [`TiffReader::set_id_from_bytes`], consumed by the
    /// next `set_id` in place of opening the file.
    mapped_bytes: Option<Vec<u8>>,
    /// Java `getMetadataOptions()`, set before `set_id`.
    metadata_options: crate::common::metadata::MetadataOptions,
    /// Java `FormatReader.metadata` (global metadata) filled by
    /// `BaseTiffReader.initStandardMetadata`. Rust keeps no separate global
    /// table: the generic TIFF path merges it into each series, and vendor
    /// wrappers that are Java `BaseTiffReader` subclasses read it through
    /// [`TiffReader::global_metadata`].
    global_metadata: HashMap<String, crate::common::metadata::MetadataValue>,
    /// The wrapping reader is a Java `BaseTiffReader` subclass: `set_id`
    /// merges `global_metadata` into every series, before the wrapper adds
    /// its own keys (Java subclasses call `super.initStandardMetadata()`
    /// first).
    base_tiff_metadata: bool,
    /// Java `BaseTiffReader.initMetadataStore` local `exif`: the first
    /// `tiffParser.getExifIFDs()` entry when the first IFD has an EXIF tag.
    exif: Option<Ifd>,
}

impl Default for TiffReader {
    fn default() -> Self {
        Self::new()
    }
}

impl TiffReader {
    pub fn new() -> Self {
        TiffReader {
            active_layout: Mutex::new(None),
            ndpi_strip: std::sync::Mutex::new(None),
            file: None,
            series: Vec::new(),
            described_series: None,
            current_series: 0,
            current_resolution: 0,
            current_public_series: 0,
            flattened_resolutions: true,
            current_resolution_metadata: None,
            ome_xml: None,
            path: None,
            companion_readers: Default::default(),
            external_sub_ifds: HashMap::new(),
            ndpi_64bit: false,
            synthetic_jpeg2000_ifds: HashMap::new(),
            no_subresolutions: false,
            thumbnail_ifds_hidden: false,
            mapped_bytes: None,
            metadata_options: Default::default(),
            global_metadata: HashMap::new(),
            base_tiff_metadata: false,
            exif: None,
        }
    }

    /// Adapter for Java `Location.mapFile(id, new ByteArrayHandle(bytes))`
    /// followed by `setId(id)` (equivalently a `TiffParser` over
    /// `new RandomAccessInputStream(bytes)`): parse a TIFF held in memory,
    /// e.g. a stream embedded in an OLE2 container, without a temp file.
    /// `id` names the stream; it is used like the path in `set_id` for
    /// relative OME-TIFF companion lookups but is never opened itself.
    /// Pixel reads work as for files; raw compressed-tile extraction
    /// (`CompressedBytes::FileRange`) is unavailable for in-memory sources.
    pub fn set_id_from_bytes(&mut self, id: &Path, bytes: Vec<u8>) -> Result<()> {
        self.mapped_bytes = Some(bytes);
        let result = crate::common::reader::FormatReader::set_id(self, id);
        self.mapped_bytes = None;
        result
    }

    fn is_mapped(&self) -> bool {
        self.file
            .as_ref()
            .is_some_and(|file| file.parser.reader.is_mapped())
    }

    /// Embedded previews expose only the first physical directory. Skip
    /// subsequent pages, OME plane reordering and external companion files.
    /// Java EPSReader parses the preview from `new RandomAccessInputStream(b)`;
    /// `path` only names it.
    pub(crate) fn from_first_ifd(bytes: Vec<u8>, path: &Path) -> Result<Self> {
        let mut parser = TiffParser::new(TiffStream::Bytes(std::io::Cursor::new(bytes)))?;
        if parser.first_ifd_offset == 0 {
            return Err(BioFormatsError::Format("TIFF preview has no IFD".into()));
        }
        let (ifd, _) = parser.read_ifd(parser.first_ifd_offset)?;
        let mut reader = Self::new();
        reader.series = Self::build_series(
            std::slice::from_ref(&ifd),
            parser.little_endian,
            false,
            crate::common::metadata::MetadataLevel::All,
        );
        if reader.series.is_empty() {
            return Err(BioFormatsError::Format("Invalid TIFF preview IFD".into()));
        }
        reader.path = Some(path.to_owned());
        reader.file = Some(TiffFile {
            parser,
            ifds: vec![ifd],
            sub_indices: HashMap::new(),
            range_file_len: None,
        });
        Ok(reader)
    }

    /// Enable Hamamatsu NDPI 64-bit ("fake BigTIFF") IFD parsing. Must be called
    /// before `set_id`. See [`TiffParser::read_ifds_ndpi64`].
    pub fn set_ndpi_64bit(&mut self, on: bool) {
        self.ndpi_64bit = on;
    }

    /// Mirror of subclasses assigning Java `noSubresolutions = true` before
    /// `initFile`. Must be called before `set_id`.
    pub fn set_no_subresolutions(&mut self, on: bool) {
        self.no_subresolutions = on;
    }

    /// Mirror of the wrapping reader extending Java `BaseTiffReader`; see
    /// `base_tiff_metadata`. Must be called before `set_id`.
    pub fn set_base_tiff_metadata(&mut self, on: bool) {
        self.base_tiff_metadata = on;
    }

    /// Behave as Java's generic `TiffReader`: keep NewSubfileType == 1 IFDs
    /// out of the series list (Java `thumbnailIFDs`). Must be called before
    /// `set_id`.
    pub fn set_thumbnail_ifds_hidden(&mut self, on: bool) {
        self.thumbnail_ifds_hidden = on;
    }

    /// Java `FormatReader.getCurrentFile()`: the file passed to `set_id`.
    pub fn current_file(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Access the series list for vendor-specific wrappers.
    pub fn series_list(&self) -> &[TiffSeries] {
        if self.series.len() <= 1 {
            return &self.series;
        }
        if let Some(cache) = &self.described_series {
            return cache.get_or_init(|| {
                let mut all = self.series.clone();
                Self::describe_all(&mut all, self.ome_xml.as_deref());
                all
            });
        }
        &self.series
    }

    fn describe_all(series: &mut [TiffSeries], xml: Option<&str>) {
        if let Some(xml) = xml {
            for s in series.iter_mut().filter(|s| s.ome_image_index.is_some()) {
                s.metadata
                    .series_metadata
                    .entry("ImageDescription".into())
                    .or_insert_with(|| {
                        crate::common::metadata::MetadataValue::String(xml.to_owned())
                    });
            }
        }
    }

    // Move the existing String between active series instead of copying
    // the entire acquisition every time the application selects a field.
    fn select_description(&mut self, next: usize) {
        if self.described_series.is_none() || self.current_series == next {
            return;
        }
        let description = self
            .series
            .get_mut(self.current_series)
            .filter(|s| s.ome_image_index.is_some())
            .and_then(|s| s.metadata.series_metadata.remove_entry("ImageDescription"));
        if let Some(s) = self
            .series
            .get_mut(next)
            .filter(|s| s.ome_image_index.is_some())
        {
            if let Some((key, value)) = description {
                s.metadata.series_metadata.insert(key, value);
            } else {
                Self::describe_all(std::slice::from_mut(s), self.ome_xml.as_deref());
            }
        }
    }

    /// Access the series list mutably (for enriching metadata in wrappers).
    pub fn series_list_mut(&mut self) -> &mut [TiffSeries] {
        // Vendor wrappers can remap the logical plane to a different IFD.
        self.ndpi_strip = Mutex::new(None);
        if let Some(cache) = self.described_series.take() {
            if let Some(series) = cache.into_inner() {
                self.series = series;
            } else {
                Self::describe_all(&mut self.series, self.ome_xml.as_deref());
            }
        }
        &mut self.series
    }

    fn resolution_count_for_series(&self, series: usize) -> usize {
        self.series
            .get(series)
            .map(|s| 1 + s.sub_resolutions.len())
            .unwrap_or(1)
    }

    fn public_series_count(&self) -> usize {
        if self.flattened_resolutions {
            self.series
                .iter()
                .map(|s| 1 + s.sub_resolutions.len())
                .sum()
        } else {
            self.series.len()
        }
    }

    fn public_series_to_core(&self, public_series: usize) -> Option<(usize, usize)> {
        if !self.flattened_resolutions {
            return (public_series < self.series.len()).then_some((public_series, 0));
        }
        let mut remaining = public_series;
        for (series, s) in self.series.iter().enumerate() {
            let count = 1 + s.sub_resolutions.len();
            if remaining < count {
                return Some((series, remaining));
            }
            remaining -= count;
        }
        None
    }

    // In the flattened view the selected public series already identifies
    // a specific sublevel. Its only logical level (0) refers to that IFD.
    fn core_resolution(&self, level: usize) -> Result<usize> {
        let max = self.resolution_count();
        if level >= max {
            return Err(BioFormatsError::Format(format!(
                "resolution level {} out of range (max {})",
                level,
                max - 1
            )));
        }
        Ok(if self.flattened_resolutions {
            self.current_resolution
        } else {
            level
        })
    }

    /// Return metadata for a logical `(series, resolution)` pair without
    /// changing the current reader position. Vendor wrappers use this to expose
    /// Java's flattened public series view while preserving the internal
    /// non-flattened pyramid.
    pub fn metadata_at(&self, series: usize, resolution: usize) -> Result<ImageMetadata> {
        let s = self
            .series
            .get(series)
            .ok_or(BioFormatsError::SeriesOutOfRange(series))?;
        let mut meta = s.metadata.clone();
        if self.described_series.is_some()
            && s.ome_image_index.is_some()
            && series != self.current_series
        {
            if let Some(xml) = self.ome_xml.as_ref() {
                meta.series_metadata.insert(
                    "ImageDescription".into(),
                    crate::common::metadata::MetadataValue::String(xml.clone()),
                );
            }
        }
        if resolution == 0 {
            return Ok(meta);
        }

        let file = self.file.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let sub_ifds = s.sub_resolutions.get(resolution - 1).ok_or_else(|| {
            BioFormatsError::Format(format!("resolution level {resolution} out of range"))
        })?;
        let first_ifd = sub_ifds
            .first()
            .and_then(|&idx| file.ifds.get(idx))
            .ok_or_else(|| {
                BioFormatsError::Format(format!("resolution level {resolution} has no planes"))
            })?;

        Self::apply_level_metadata(&mut meta, first_ifd);
        meta.image_count = sub_ifds.len() as u32;
        Ok(meta)
    }

    fn apply_level_metadata(meta: &mut ImageMetadata, first_ifd: &Ifd) {
        use crate::common::metadata::{scaled_physical_size_by_pixel_count, MetadataValue};
        // A reduced level may have a different palette, or none at all.
        meta.lookup_table = ifd_palette(first_ifd);
        meta.is_indexed = meta.lookup_table.is_some();
        let (full_x, full_y) = (meta.size_x, meta.size_y);
        meta.size_x = first_ifd.image_width().unwrap_or(meta.size_x);
        meta.size_y = first_ifd.image_length().unwrap_or(meta.size_y);
        // A pyramid level spans the same field of view. The two axes
        // can round differently. Synthetic JPEG 2000 levels also inherit
        // the original IFD's tags, so use the actual pixel counts.
        for (key, full, reduced) in [
            ("PhysicalSizeX", full_x, meta.size_x),
            ("PhysicalSizeY", full_y, meta.size_y),
        ] {
            if let Some(MetadataValue::Float(size)) = meta.series_metadata.get_mut(key) {
                if let Some(scaled) =
                    scaled_physical_size_by_pixel_count(Some(*size), full, reduced)
                        .filter(|v| v.is_finite() && *v > 0.)
                {
                    *size = scaled;
                }
            }
        }
    }

    // OMETiffReader.addSubResolutions repopulates Pixels for every
    // flattened series. Keep the acquisition XML untouched and project
    // the public view only when the structured metadata is requested.
    fn project_ome_levels(&self, ome: &mut crate::common::ome_metadata::OmeMetadata) {
        use crate::common::metadata::scaled_physical_size_by_pixel_count;
        use crate::common::ome_metadata::{OmeAnnotation, OmePixels};

        let expanded = (self.flattened_resolutions
            && self.series.iter().any(|s| !s.sub_resolutions.is_empty()))
            || self.series.windows(2).any(|s| {
                s[0].ome_image_index.is_some() && s[0].ome_image_index == s[1].ome_image_index
            });
        if self.flattened_resolutions || expanded {
            // OMETiffReader clears the resolution values even if no
            // SubIFDs were resolved. Keep the annotation IDs intact.
            for annotation in &mut ome.annotations {
                if let OmeAnnotation::MapAnnotation {
                    namespace: Some(ns),
                    values,
                    ..
                } = annotation
                {
                    if ns == "openmicroscopy.org/PyramidResolution" {
                        values.clear();
                    }
                }
            }
        }
        if self
            .series
            .iter()
            .any(|s| s.ome_image_index.is_none_or(|i| i >= ome.images.len()))
        {
            for (image, series) in ome.images.iter_mut().zip(&self.series) {
                if let Some(pixels) = &mut image.pixels {
                    pixels.is_little_endian = series.metadata.is_little_endian;
                }
            }
            return;
        }

        // A TIFF directory can correct the XML's storage type, sample
        // count or singleton axes, even when there are no reduced levels.
        let mut previous = None;
        for series in &self.series {
            if previous == series.ome_image_index {
                continue;
            }
            previous = series.ome_image_index;
            let image = &mut ome.images[series.ome_image_index.unwrap()];
            let meta = &series.metadata;
            if let Some(old) = &image.pixels {
                let samples = crate::common::ome_metadata::rgb_channel_count(meta);
                let channels = (meta.size_c / samples).max(1);
                if old.size_c != meta.size_c {
                    image.channels.truncate(channels as usize);
                    image.light_paths.truncate(channels as usize);
                    for channel in &mut image.channels {
                        channel.samples_per_pixel = samples;
                    }
                }
                if (old.size_z, old.size_c, old.size_t) != (meta.size_z, meta.size_c, meta.size_t) {
                    image.planes.retain(|p| {
                        p.the_z < meta.size_z && p.the_c < channels && p.the_t < meta.size_t
                    });
                }
            }
            image.pixels = Some(OmePixels::from(meta));
        }
        // Zero-plane images are omitted by the reader. Remap their
        // successors even when the remaining series have no pyramid.
        if !expanded && self.series.len() == ome.images.len() {
            return;
        }

        let mut original = std::mem::take(&mut ome.images);
        let mut base_indices = vec![None; original.len()];
        ome.images.reserve(self.public_series_count());
        for series in &self.series {
            let index = series.ome_image_index.unwrap();
            let base_index = *base_indices[index].get_or_insert(ome.images.len());
            let levels = if self.flattened_resolutions {
                series.sub_resolutions.len()
            } else {
                0
            };
            for level in 0..=levels {
                // Use just the geometry. Constructing metadata_at here would
                // copy XML and the full palette for every reduced level.
                let mut pixels = OmePixels::from(&series.metadata);
                if level > 0 {
                    if let Some(ifd) = series.sub_resolutions[level - 1]
                        .first()
                        .and_then(|&i| self.ifd(i))
                    {
                        pixels.size_x = ifd.image_width().unwrap_or(pixels.size_x);
                        pixels.size_y = ifd.image_length().unwrap_or(pixels.size_y);
                    }
                }
                // Move the acquisition once and clone only actual previews.
                let mut image = if ome.images.len() == base_index {
                    std::mem::take(&mut original[index])
                } else {
                    let source = &ome.images[base_index];
                    let mut image = source.clone();
                    if let Some(base) = &source.pixels {
                        image.physical_size_x = scaled_physical_size_by_pixel_count(
                            source.physical_size_x,
                            base.size_x,
                            pixels.size_x,
                        );
                        image.physical_size_y = scaled_physical_size_by_pixel_count(
                            source.physical_size_y,
                            base.size_y,
                            pixels.size_y,
                        );
                    }
                    // ROI coordinates are expressed in full-resolution pixels.
                    image.roi_refs.clear();
                    image
                };
                image.pixels = Some(pixels);
                ome.images.push(image);
            }
        }
        // Plate wells reference the acquisition images, never their previews.
        for plate in &mut ome.plates {
            for well in &mut plate.wells {
                for sample in &mut well.well_samples {
                    sample.image_ref = sample
                        .image_ref
                        .and_then(|i| base_indices.get(i).copied().flatten());
                }
            }
        }
    }

    /// Replace the entire series list (used by vendor wrappers such as SVS that
    /// need to regroup the IFD chain into resolution levels of a single series).
    /// Resets the current series/resolution to 0.
    pub fn replace_series(&mut self, mut series: Vec<TiffSeries>) {
        self.ndpi_strip = Mutex::new(None);
        self.described_series = None;
        // Java global metadata outlives a vendor re-layout of the series.
        if self.base_tiff_metadata {
            for series in &mut series {
                for (key, value) in &self.global_metadata {
                    series
                        .metadata
                        .series_metadata
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        self.series = series;
        self.current_series = 0;
        self.current_resolution = 0;
        self.current_public_series = 0;
        self.current_resolution_metadata = None;
    }

    /// Flatten each series' resolution pyramid into independent top-level series,
    /// mirroring Java's default `ImageReader` behaviour (flattenedResolutions =
    /// true): every (series, resolution) pair becomes its own series with
    /// `resolutionCount == 1`. The per-resolution `sizeX`/`sizeY`/`imageCount`
    /// are taken from each level's first IFD. Whole-slide vendor wrappers (SVS,
    /// SCN, NDPI) call this so their flattened series count and per-series
    /// dimensions match Java's reference output.
    pub fn flatten_resolutions_into_series(&mut self) -> Result<()> {
        self.ndpi_strip = Mutex::new(None);
        self.select_description(0);
        if let Some(cache) = &mut self.described_series {
            cache.take();
        }
        let old = std::mem::take(&mut self.series);
        let mut flat: Vec<TiffSeries> = Vec::with_capacity(old.len());
        for mut base in old {
            let levels = std::mem::take(&mut base.sub_resolutions);
            base.metadata.resolution_count = 1;
            // Each level reads its own ColorMap. Avoid copying the main
            // palette and plane map just to discard them for every level.
            let palette = base.metadata.lookup_table.take();
            let description = self.described_series.as_ref().and_then(|_| {
                base.metadata
                    .series_metadata
                    .remove_entry("ImageDescription")
            });
            let base_idx = flat.len();
            flat.push(base);
            for level in levels {
                let mut meta = flat[base_idx].metadata.clone();
                if let Some(ifd) = level.first().and_then(|&idx| self.ifd(idx)) {
                    Self::apply_level_metadata(&mut meta, ifd);
                }
                // Complete levels preserve Z/C/T, including generic TIFF
                // stacks whose pages are time points. SVS can have fewer Zs.
                if level.len() != meta.image_count as usize {
                    meta.size_z = level.len() as u32;
                }
                meta.image_count = level.len() as u32;
                // Local levels need only their IFD indices. Avoid a second,
                // much larger per-plane array when flattening a local pyramid.
                let external_planes = if self.external_sub_ifds.is_empty() {
                    Vec::new()
                } else {
                    level
                        .iter()
                        .map(|idx| self.external_sub_ifds.get(idx).cloned())
                        .collect()
                };
                flat.push(TiffSeries {
                    ome_image_index: flat[base_idx].ome_image_index,
                    ifd_indices: level,
                    plane_ifd_indices: Vec::new(),
                    metadata: meta,
                    sub_resolutions: Vec::new(),
                    external_planes,
                });
            }
            flat[base_idx].metadata.lookup_table = palette;
            if let Some((key, value)) = description {
                flat[base_idx].metadata.series_metadata.insert(key, value);
            }
        }
        self.series = flat;
        self.current_series = 0;
        self.current_resolution = 0;
        self.current_public_series = 0;
        self.current_resolution_metadata = None;
        Ok(())
    }

    /// Regroup every parsed IFD as an independent top-level series.
    ///
    /// Vendor TIFF wrappers such as Imacon use `BaseTiffReader` but override
    /// `initStandardMetadata` so that each main IFD is a separate series even
    /// when the generic TIFF reader would group same-sized pages into T.
    pub fn split_ifds_into_single_ifd_series_xyczt(&mut self) -> Result<()> {
        let Some(file) = self.file.as_ref() else {
            return Err(BioFormatsError::NotInitialized);
        };
        let little_endian = self.is_little_endian();
        // Java PyramidTiffReader sets noSubresolutions: each physical main
        // IFD is one core, and no JPEG 2000 levels are synthesized.
        let physical = file.ifds.len() - self.synthetic_jpeg2000_ifds.len();
        let mut series = Vec::with_capacity(physical);
        for (ifd_index, ifd) in file.ifds[..physical].iter().enumerate() {
            let info = Self::ifd_info(ifd, little_endian)?;
            let is_cfa = ifd.get_u16(tag::PHOTOMETRIC_INTERPRETATION) == Some(32803);
            let samples = if is_cfa { 3 } else { info.samples_per_pixel };
            let is_rgb = samples > 1 || info.photometric == Photometric::Rgb || is_cfa;
            let lookup_table = ifd_palette(ifd);
            let is_indexed = lookup_table.is_some();
            let mut metadata = ImageMetadata {
                size_x: info.width,
                size_y: info.height,
                size_z: 1,
                size_c: if is_rgb { u32::from(samples) } else { 1 },
                size_t: 1,
                pixel_type: info.pixel_type,
                bits_per_pixel: (info.bits_per_sample),
                image_count: 1,
                dimension_order: DimensionOrder::XYCZT,
                is_rgb,
                is_interleaved: false,
                is_indexed,
                is_little_endian: little_endian,
                resolution_count: 1,
                thumbnail: false,
                false_color: true,
                series_metadata: HashMap::new(),
                lookup_table,
                modulo_z: None,
                modulo_c: None,
                modulo_t: None,
            };
            if let Some(desc) = ifd.get_str(tag::IMAGE_DESCRIPTION) {
                metadata.series_metadata.insert(
                    "ImageDescription".into(),
                    crate::common::metadata::MetadataValue::String(desc.to_owned()),
                );
            }
            series.push(TiffSeries {
                ifd_indices: vec![ifd_index],
                plane_ifd_indices: Vec::new(),
                metadata,
                sub_resolutions: Vec::new(),
                external_planes: Vec::new(),
                ome_image_index: None,
            });
        }
        self.replace_series(series);
        Ok(())
    }

    /// Number of parsed IFDs in the open file. Synthetic JPEG 2000 levels
    /// are appended last and, like Java's `subResolutionIFDs`, are not part
    /// of the IFD list that vendor wrappers enumerate.
    pub fn ifd_count(&self) -> usize {
        self.file
            .as_ref()
            .map(|f| f.ifds.len() - self.synthetic_jpeg2000_ifds.len())
            .unwrap_or(0)
    }

    /// Whether the file was parsed as little-endian.
    pub fn is_little_endian(&self) -> bool {
        self.file
            .as_ref()
            .map(|f| f.parser.little_endian)
            .unwrap_or(true)
    }

    /// Access a raw IFD by index (for extracting vendor-specific tags).
    pub fn ifd(&self, index: usize) -> Option<&Ifd> {
        self.file.as_ref().and_then(|f| f.ifds.get(index))
    }

    /// Mutable access to a parsed IFD. Used by vendor wrappers (e.g. NDPI) that
    /// must rewrite strip/tile offset arrays after parsing — for instance to
    /// apply NDPI's >4 GB high-word offset corrections before pixel reads.
    pub fn ifd_mut(&mut self, index: usize) -> Option<&mut Ifd> {
        self.active_layout = Mutex::new(None);
        self.ndpi_strip = Mutex::new(None);
        self.file.as_mut().and_then(|f| f.ifds.get_mut(index))
    }

    /// Java `BaseTiffReader.getImageCreationDate`: the DATE_TIME tag of
    /// `ifds.get(0)` (the first main IFD that is not a NewSubfileType == 1
    /// thumbnail). Java returns element 0 of a multi-string value; Rust's ASCII
    /// view joins segments with '\n'.
    pub(crate) fn get_image_creation_date(&self) -> Option<&str> {
        self.first_ifd()?
            .get_str(tag::DATE_TIME)?
            .split('\n')
            .next()
    }

    /// Java `ifds.get(0)` in BaseTiffReader: MinimalTiffReader moves
    /// NewSubfileType == 1 main IFDs into `thumbnailIFDs`.
    fn first_ifd(&self) -> Option<&Ifd> {
        let ifds = &self.file.as_ref()?.ifds;
        ifds.iter()
            .find(|ifd| ifd.get_u32(tag::NEW_SUBFILE_TYPE) != Some(1))
            .or(ifds.first())
    }

    /// Java `getGlobalMetadata()` as filled by
    /// `BaseTiffReader.initStandardMetadata`; empty at `MetadataLevel::Minimal`.
    /// Vendor wrappers that are Java `BaseTiffReader` subclasses merge it.
    pub fn global_metadata(&self) -> &HashMap<String, crate::common::metadata::MetadataValue> {
        &self.global_metadata
    }

    /// Java `BaseTiffReader.initStandardMetadata`. `ifds` is Java's `ifds`
    /// (MinimalTiffReader.initFile: the main IFDs without NewSubfileType == 1
    /// thumbnails unless the file has a single IFD); `main_ifds` is
    /// `tiffParser.getMainIFDs()`.
    fn base_init_standard_metadata(
        ifds: &[&Ifd],
        main_ifds: &[Ifd],
        parser: &mut TiffParser<TiffStream>,
        level: crate::common::metadata::MetadataLevel,
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
    ) {
        if level == crate::common::metadata::MetadataLevel::Minimal {
            return;
        }
        let Some(&first_ifd) = ifds.first() else {
            return;
        };

        for (i, ifd) in ifds.iter().enumerate() {
            Self::put_ifd(meta, &format!("PageName #{i}"), ifd, tag::PAGE_NAME);
        }

        Self::put_ifd(meta, "ImageWidth", first_ifd, tag::IMAGE_WIDTH);
        Self::put_ifd(meta, "ImageLength", first_ifd, tag::IMAGE_LENGTH);
        Self::put_ifd(meta, "BitsPerSample", first_ifd, tag::BITS_PER_SAMPLE);

        // retrieve EXIF values, if available

        if first_ifd.entries.contains_key(&tag::EXIF) {
            // TiffParser.getExifIFDs(): the EXIF directory of every main IFD.
            let exif_offset = main_ifds
                .iter()
                .map(|ifd| ifd.get_u64(tag::EXIF).unwrap_or(0))
                .find(|&offset| offset != 0);
            if let Some(Ok((exif, _))) = exif_offset.map(|offset| parser.read_ifd(offset)) {
                // TiffParser.getIFD stores the byte order and BigTIFF flag
                // in every IFD under keys 0 and 1.
                meta.insert(
                    super::ifd::get_ifd_tag_name(0),
                    crate::common::metadata::MetadataValue::Bool(parser.little_endian),
                );
                meta.insert(
                    super::ifd::get_ifd_tag_name(1),
                    crate::common::metadata::MetadataValue::Bool(matches!(
                        parser.variant,
                        super::parser::TiffVariant::Big
                    )),
                );
                for (&key, value) in &exif.entries {
                    // addGlobalMeta(getExifTagName(k), exif.get(key)): the raw
                    // value object, not `put`. Java keeps byte arrays as
                    // byte[] objects.
                    let value = match value {
                        IfdValue::Byte(bytes) | IfdValue::Undefined(bytes) if bytes.len() != 1 => {
                            crate::common::metadata::MetadataValue::Bytes(bytes.clone())
                        }
                        _ => Self::get_ifd_value(value),
                    };
                    meta.insert(super::ifd::get_ifd_tag_name(key), value);
                }
            }
        }

        // TiffCompression.get(code).getCodecName()
        let comp = match first_ifd.get_u32(tag::COMPRESSION).unwrap_or(1) {
            0 | 1 => Some("Uncompressed"),
            2 => Some("CCITT Group 3 1-Dimensional Modified Huffman"),
            3 => Some("CCITT T.4 bi-level encoding (Group 3 Fax)"),
            4 => Some("CCITT T.6 bi-level encoding (Group 4 Fax)"),
            5 => Some("LZW"),
            6 => Some("Old JPEG"),
            7 | 33007 => Some("JPEG"),
            32773 => Some("PackBits"),
            8 | 32946 => Some("Deflate (Zlib)"),
            32809 => Some("Thunderscan"),
            33003 | 33005 | 34712 => Some("JPEG-2000"),
            33004 => Some("JPEG-2000 Lossy"),
            34713 => Some("Nikon"),
            22610 => Some("JPEG-XR"),
            50000 => Some("Zstandard"),
            _ => None,
        };
        Self::put(
            meta,
            "Compression",
            comp.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        // IFD.getPhotometricInterpretation(): PhotoInterp name and metadata type
        let photo = match first_ifd.get(tag::PHOTOMETRIC_INTERPRETATION) {
            Some(_) => Self::get_ifd_int_value(first_ifd, tag::PHOTOMETRIC_INTERPRETATION),
            None if first_ifd.get_u32(tag::COMPRESSION) == Some(6) => 2,
            None => 1,
        };
        let (photo_interp, meta_data_photo_interp) = match photo {
            0 => (Some("WhiteIsZero"), Some("Monochrome")),
            1 => (Some("BlackIsZero"), Some("Monochrome")),
            2 => (Some("RGB"), Some("RGB")),
            3 => (Some("Palette"), Some("Monochrome")),
            4 => (Some("Transparency Mask"), Some("RGB")),
            5 => (Some("CMYK"), Some("CMYK")),
            6 => (Some("YCbCr"), Some("RGB")),
            8 => (Some("CIELAB"), Some("RGB")),
            32803 => (Some("Color Filter Array"), Some("RGB")),
            _ => (None, None),
        };
        Self::put(
            meta,
            "PhotometricInterpretation",
            photo_interp.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );
        Self::put(
            meta,
            "MetaDataPhotometricInterpretation",
            meta_data_photo_interp
                .map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_int(meta, "CellWidth", first_ifd, tag::CELL_WIDTH);
        Self::put_int(meta, "CellLength", first_ifd, tag::CELL_LENGTH);

        let or = Self::get_ifd_int_value(first_ifd, tag::ORIENTATION);

        // adjust the width and height if necessary
        if or == 8 {
            Self::put_ifd(meta, "ImageWidth", first_ifd, tag::IMAGE_LENGTH);
            Self::put_ifd(meta, "ImageLength", first_ifd, tag::IMAGE_WIDTH);
        }

        // there is no case 0
        let orientation = match or {
            1 => Some("1st row -> top; 1st column -> left"),
            2 => Some("1st row -> top; 1st column -> right"),
            3 => Some("1st row -> bottom; 1st column -> right"),
            4 => Some("1st row -> bottom; 1st column -> left"),
            5 => Some("1st row -> left; 1st column -> top"),
            6 => Some("1st row -> right; 1st column -> top"),
            7 => Some("1st row -> right; 1st column -> bottom"),
            8 => Some("1st row -> left; 1st column -> bottom"),
            _ => None,
        };
        Self::put(
            meta,
            "Orientation",
            orientation.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );
        Self::put_int(meta, "SamplesPerPixel", first_ifd, tag::SAMPLES_PER_PIXEL);

        Self::put_ifd(meta, "Software", first_ifd, tag::SOFTWARE);
        Self::put_ifd(meta, "Instrument Make", first_ifd, tag::MAKE);
        Self::put_ifd(meta, "Instrument Model", first_ifd, tag::MODEL);
        Self::put_ifd(meta, "Document Name", first_ifd, tag::DOCUMENT_NAME);
        // getImageCreationDate(): element 0 of a multi-string DATE_TIME
        let date_time = first_ifd
            .get_str(tag::DATE_TIME)
            .and_then(|date| date.split('\n').next());
        Self::put(
            meta,
            "DateTime",
            date_time.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );
        Self::put_ifd(meta, "Artist", first_ifd, tag::ARTIST);

        Self::put_ifd(meta, "HostComputer", first_ifd, tag::HOST_COMPUTER);
        Self::put_ifd(meta, "Copyright", first_ifd, tag::COPYRIGHT);

        Self::put_ifd(meta, "NewSubfileType", first_ifd, tag::NEW_SUBFILE_TYPE);

        let thresh = Self::get_ifd_int_value(first_ifd, tag::THRESHHOLDING);
        let threshholding = match thresh {
            1 => Some("No dithering or halftoning"),
            2 => Some("Ordered dithering or halftoning"),
            3 => Some("Randomized error diffusion"),
            _ => None,
        };
        Self::put(
            meta,
            "Threshholding",
            threshholding.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        let fill = Self::get_ifd_int_value(first_ifd, tag::FILL_ORDER);
        let fill_order = match fill {
            1 => Some(
                "Pixels with lower column values are stored in the higher order bits of a byte",
            ),
            2 => {
                Some("Pixels with lower column values are stored in the lower order bits of a byte")
            }
            _ => None,
        };
        Self::put(
            meta,
            "FillOrder",
            fill_order.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_int(meta, "Make", first_ifd, tag::MAKE);
        Self::put_int(meta, "Model", first_ifd, tag::MODEL);
        Self::put_int(meta, "MinSampleValue", first_ifd, tag::MIN_SAMPLE_VALUE);
        Self::put_int(meta, "MaxSampleValue", first_ifd, tag::MAX_SAMPLE_VALUE);

        Self::put_double(meta, "XResolution", first_ifd, tag::X_RESOLUTION);
        Self::put_double(meta, "YResolution", first_ifd, tag::Y_RESOLUTION);

        let planar = Self::get_ifd_int_value(first_ifd, tag::PLANAR_CONFIGURATION);
        let planar_config = match planar {
            1 => Some("Chunky"),
            2 => Some("Planar"),
            _ => None,
        };
        Self::put(
            meta,
            "PlanarConfiguration",
            planar_config.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_double(meta, "XPosition", first_ifd, tag::X_POSITION);
        Self::put_double(meta, "YPosition", first_ifd, tag::Y_POSITION);
        Self::put_int(meta, "FreeOffsets", first_ifd, tag::FREE_OFFSETS);
        Self::put_int(meta, "FreeByteCounts", first_ifd, tag::FREE_BYTE_COUNTS);
        Self::put_int(meta, "GrayResponseUnit", first_ifd, tag::GRAY_RESPONSE_UNIT);
        Self::put_int(
            meta,
            "GrayResponseCurve",
            first_ifd,
            tag::GRAY_RESPONSE_CURVE,
        );
        Self::put_int(meta, "T4Options", first_ifd, tag::T4_OPTIONS);
        Self::put_int(meta, "T6Options", first_ifd, tag::T6_OPTIONS);

        let res = Self::get_ifd_int_value(first_ifd, tag::RESOLUTION_UNIT);
        let res_unit = match res {
            1 => Some("None"),
            2 => Some("Inch"),
            3 => Some("Centimeter"),
            _ => None,
        };
        Self::put(
            meta,
            "ResolutionUnit",
            res_unit.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_string(meta, "PageNumber", first_ifd, tag::PAGE_NUMBER);
        Self::put_int(meta, "TransferFunction", first_ifd, tag::TRANSFER_FUNCTION);

        let predict = Self::get_ifd_int_value(first_ifd, tag::PREDICTOR);
        let predictor = match predict {
            1 => Some("No prediction scheme"),
            2 => Some("Horizontal differencing"),
            _ => None,
        };
        Self::put(
            meta,
            "Predictor",
            predictor.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_int(meta, "WhitePoint", first_ifd, tag::WHITE_POINT);
        Self::put_int(
            meta,
            "PrimaryChromacities",
            first_ifd,
            tag::PRIMARY_CHROMATICITIES,
        );

        Self::put_int(meta, "HalftoneHints", first_ifd, tag::HALFTONE_HINTS);
        Self::put_int(meta, "TileWidth", first_ifd, tag::TILE_WIDTH);
        Self::put_int(meta, "TileLength", first_ifd, tag::TILE_LENGTH);
        Self::put_int(meta, "TileOffsets", first_ifd, tag::TILE_OFFSETS);
        Self::put_int(meta, "TileByteCounts", first_ifd, tag::TILE_BYTE_COUNTS);

        let ink = Self::get_ifd_int_value(first_ifd, tag::INK_SET);
        let ink_set = match ink {
            1 => Some("CMYK"),
            2 => Some("Other"),
            _ => None,
        };
        Self::put(
            meta,
            "InkSet",
            ink_set.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_int(meta, "InkNames", first_ifd, tag::INK_NAMES);
        Self::put_int(meta, "NumberOfInks", first_ifd, tag::NUMBER_OF_INKS);
        Self::put_int(meta, "DotRange", first_ifd, tag::DOT_RANGE);
        Self::put_ifd(meta, "TargetPrinter", first_ifd, tag::TARGET_PRINTER);
        Self::put_int(meta, "ExtraSamples", first_ifd, tag::EXTRA_SAMPLES);

        let fmt = Self::get_ifd_int_value(first_ifd, tag::SAMPLE_FORMAT);
        let sample_format = match fmt {
            1 => Some("unsigned integer"),
            2 => Some("two's complement signed integer"),
            3 => Some("IEEE floating point"),
            4 => Some("undefined"),
            _ => None,
        };
        Self::put(
            meta,
            "SampleFormat",
            sample_format.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_ifd(meta, "SMinSampleValue", first_ifd, tag::S_MIN_SAMPLE_VALUE);
        Self::put_ifd(meta, "SMaxSampleValue", first_ifd, tag::S_MAX_SAMPLE_VALUE);
        Self::put_int(meta, "TransferRange", first_ifd, tag::TRANSFER_RANGE);

        let jpeg = Self::get_ifd_int_value(first_ifd, tag::JPEG_PROC);
        let jpeg_proc = match jpeg {
            1 => Some("baseline sequential process"),
            14 => Some("lossless process with Huffman coding"),
            _ => None,
        };
        Self::put(
            meta,
            "JPEGProc",
            jpeg_proc.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_int(
            meta,
            "JPEGInterchangeFormat",
            first_ifd,
            tag::JPEG_INTERCHANGE_FORMAT,
        );
        Self::put_int(
            meta,
            "JPEGRestartInterval",
            first_ifd,
            tag::JPEG_RESTART_INTERVAL,
        );

        Self::put_int(
            meta,
            "JPEGLosslessPredictors",
            first_ifd,
            tag::JPEG_LOSSLESS_PREDICTORS,
        );
        Self::put_int(
            meta,
            "JPEGPointTransforms",
            first_ifd,
            tag::JPEG_POINT_TRANSFORMS,
        );
        Self::put_int(meta, "JPEGQTables", first_ifd, tag::JPEG_Q_TABLES);
        Self::put_int(meta, "JPEGDCTables", first_ifd, tag::JPEG_DC_TABLES);
        Self::put_int(meta, "JPEGACTables", first_ifd, tag::JPEG_AC_TABLES);
        Self::put_int(
            meta,
            "YCbCrCoefficients",
            first_ifd,
            tag::YCBCR_COEFFICIENTS,
        );

        let ycbcr = Self::get_ifd_int_value(first_ifd, tag::YCBCR_SUBSAMPLING);
        let sub_sampling = match ycbcr {
            1 => Some("chroma image dimensions = luma image dimensions"),
            2 => Some("chroma image dimensions are half the luma image dimensions"),
            4 => Some("chroma image dimensions are 1/4 the luma image dimensions"),
            _ => None,
        };
        Self::put(
            meta,
            "YCbCrSubSampling",
            sub_sampling.map(|s| crate::common::metadata::MetadataValue::String(s.into())),
        );

        Self::put_int(
            meta,
            "YCbCrPositioning",
            first_ifd,
            tag::Y_CB_CR_POSITIONING,
        );
        Self::put_int(
            meta,
            "ReferenceBlackWhite",
            first_ifd,
            tag::REFERENCE_BLACK_WHITE,
        );

        // bits per sample and number of channels
        // IFD.getBitsPerSample(): {1} when absent, padded to SamplesPerPixel
        let q = first_ifd.bits_per_sample();
        let bps = i32::from(q[0]);
        let mut num_c = q.len().max(usize::from(first_ifd.samples_per_pixel())) as i32;

        // numC isn't set properly if we have an indexed color image, so we need
        // to reset it here

        if photo == 3 || photo == 32803 {
            num_c = 3;
        }

        Self::put_int_value(meta, "BitsPerSample", bps);
        Self::put_int_value(meta, "NumberOfChannels", num_c);
    }

    /// Java `BaseTiffReader.put(String, Object)`: skip null, trim strings.
    /// Arrays arrive already rendered as `[a, b]` by `get_ifd_value`.
    fn put(
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
        key: &str,
        value: Option<crate::common::metadata::MetadataValue>,
    ) {
        let Some(value) = value else {
            return;
        };
        let value = match value {
            crate::common::metadata::MetadataValue::String(s) => {
                crate::common::metadata::MetadataValue::String(s.trim().to_string())
            }
            other => other,
        };
        meta.insert(key.to_string(), value);
    }

    /// Java `BaseTiffReader.put(String, int)`: -1 indicates a missing value.
    fn put_int_value(
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
        key: &str,
        value: i32,
    ) {
        if value == -1 {
            return; // indicates missing value
        }
        meta.insert(
            key.to_string(),
            crate::common::metadata::MetadataValue::Int(i64::from(value)),
        );
    }

    /// Java `BaseTiffReader.put(String, IFD, int)`.
    fn put_ifd(
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
        key: &str,
        ifd: &Ifd,
        tag: u16,
    ) {
        Self::put(meta, key, ifd.get(tag).map(Self::get_ifd_value));
    }

    /// Java `BaseTiffReader.putInt`.
    fn put_int(
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
        key: &str,
        ifd: &Ifd,
        tag: u16,
    ) {
        Self::put_int_value(meta, key, Self::get_ifd_int_value(ifd, tag));
    }

    /// Java `BaseTiffReader.putString`: `IFD.getIFDStringValue` joins array
    /// elements with ' '; a scalar number fails the String check, leaving "".
    fn put_string(
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
        key: &str,
        ifd: &Ifd,
        tag: u16,
    ) {
        let value = ifd.get(tag).map(|value| match Self::get_ifd_value(value) {
            crate::common::metadata::MetadataValue::String(s)
                if s.starts_with('[')
                    && s.ends_with(']')
                    && !matches!(value, IfdValue::Ascii(_)) =>
            {
                s[1..s.len() - 1].replace(", ", " ")
            }
            crate::common::metadata::MetadataValue::String(s)
                if matches!(value, IfdValue::Ascii(_)) =>
            {
                s.replace('\n', " ")
            }
            _ => String::new(),
        });
        Self::put(
            meta,
            key,
            value.map(crate::common::metadata::MetadataValue::String),
        );
    }

    /// Java `BaseTiffReader.putDouble`: only scalar `Number` values.
    fn put_double(
        meta: &mut HashMap<String, crate::common::metadata::MetadataValue>,
        key: &str,
        ifd: &Ifd,
        tag: u16,
    ) {
        let Some(value) = ifd.get(tag) else {
            return;
        };
        if matches!(value, IfdValue::Ascii(_)) || value.as_vec_f64().len() != 1 {
            return;
        }
        Self::put(
            meta,
            key,
            Some(crate::common::metadata::MetadataValue::Float(
                value.as_vec_f64()[0],
            )),
        );
    }

    /// Adapter for the object `TiffParser.getIFDValue` stores (a scalar for
    /// count 1, else a primitive array) as Java's `put` renders it: arrays
    /// become `[a, b]`; RATIONALs print `numer/denom`. ASCII values that
    /// Java splits into a `String[]` at NULs reach Rust joined with '\n'.
    fn get_ifd_value(value: &IfdValue) -> crate::common::metadata::MetadataValue {
        use crate::common::metadata::MetadataValue;
        fn list<T: ToString>(items: impl Iterator<Item = T>) -> MetadataValue {
            let items: Vec<String> = items.map(|item| item.to_string()).collect();
            MetadataValue::String(format!("[{}]", items.join(", ")))
        }
        match value {
            IfdValue::Ascii(s) if s.contains('\n') => list(s.split('\n')),
            IfdValue::Ascii(s) => MetadataValue::String(s.clone()),
            IfdValue::Byte(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0])),
            IfdValue::Byte(v) => list(v.iter()),
            IfdValue::SByte(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0])),
            IfdValue::SByte(v) => list(v.iter()),
            IfdValue::Undefined(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0] as i8)),
            IfdValue::Undefined(v) => list(v.iter().map(|&b| b as i8)),
            IfdValue::Short(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0])),
            IfdValue::Short(v) => list(v.iter()),
            IfdValue::SharedShort(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0])),
            IfdValue::SharedShort(v) => list(v.iter()),
            IfdValue::SShort(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0])),
            IfdValue::SShort(v) => list(v.iter()),
            IfdValue::Long(v) | IfdValue::IFD(v) if v.len() == 1 => {
                MetadataValue::Int(i64::from(v[0]))
            }
            IfdValue::Long(v) | IfdValue::IFD(v) => list(v.iter()),
            IfdValue::SLong(v) if v.len() == 1 => MetadataValue::Int(i64::from(v[0])),
            IfdValue::SLong(v) => list(v.iter()),
            IfdValue::Long8(v) | IfdValue::IFD8(v) if v.len() == 1 => {
                MetadataValue::Int(v[0] as i64)
            }
            IfdValue::Long8(v) | IfdValue::IFD8(v) => list(v.iter().map(|&x| x as i64)),
            IfdValue::SLong8(v) if v.len() == 1 => MetadataValue::Int(v[0]),
            IfdValue::SLong8(v) => list(v.iter()),
            IfdValue::Rational(v) | IfdValue::SRational(v) if v.len() == 1 => {
                MetadataValue::String(format!("{}/{}", v[0].0, v[0].1))
            }
            IfdValue::Rational(v) | IfdValue::SRational(v) => {
                list(v.iter().map(|(n, d)| format!("{n}/{d}")))
            }
            IfdValue::Float(v) if v.len() == 1 => MetadataValue::Float(f64::from(v[0])),
            IfdValue::Float(v) => list(v.iter().map(|x| format!("{x:?}"))),
            IfdValue::Double(v) if v.len() == 1 => MetadataValue::Float(v[0]),
            IfdValue::Double(v) => list(v.iter().map(|x| format!("{x:?}"))),
        }
    }

    /// Java `IFD.getIFDIntValue(tag)`: the (first) numeric value as an int,
    /// -1 when absent or not numeric.
    fn get_ifd_int_value(ifd: &Ifd, tag: u16) -> i32 {
        match ifd.get(tag) {
            None | Some(IfdValue::Ascii(_)) => -1,
            // TiffParser keeps BigTIFF strip/tile offsets and byte counts as
            // an OnDemandLongArray, which is neither a Number nor an array.
            Some(IfdValue::Long8(v)) | Some(IfdValue::IFD8(v))
                if v.len() > 1
                    && matches!(
                        tag,
                        tag::STRIP_OFFSETS
                            | tag::TILE_OFFSETS
                            | tag::STRIP_BYTE_COUNTS
                            | tag::TILE_BYTE_COUNTS
                    ) =>
            {
                -1
            }
            Some(IfdValue::Rational(v)) | Some(IfdValue::SRational(v)) => match v.first() {
                // TiffRational.intValue(): (int) (denom == 0 ? Long.MAX_VALUE : numer / denom)
                Some(&(_, 0)) => i64::MAX as i32,
                Some(&(n, d)) => (i64::from(n) / i64::from(d)) as i32,
                None => -1,
            },
            Some(IfdValue::Float(v)) => v.first().map_or(-1, |&x| x as i32),
            Some(IfdValue::Double(v)) => v.first().map_or(-1, |&x| x as i32),
            Some(IfdValue::SByte(v)) => v.first().map_or(-1, |&x| i32::from(x)),
            Some(IfdValue::Undefined(v)) => v.first().map_or(-1, |&x| i32::from(x as i8)),
            Some(IfdValue::SShort(v)) => v.first().map_or(-1, |&x| i32::from(x)),
            Some(IfdValue::SLong(v)) => v.first().map_or(-1, |&x| x),
            Some(IfdValue::SLong8(v)) => v.first().map_or(-1, |&x| x as i32),
            Some(value) => value.as_u64().map_or(-1, |x| x as i32),
        }
    }

    /// Java `TiffReader.initStandardMetadata` after `super`: the reusable
    /// proprietary tags (65000-65535) and the MetaMorph comment check; the
    /// ImageJ / MetaMorph / INI comment parsing itself happens per series in
    /// `build_series`. Merges everything into each series, as Rust has no
    /// separate global metadata table.
    fn init_standard_metadata(&mut self) {
        use crate::common::metadata::{MetadataLevel, MetadataValue};
        let level = self.metadata_options.level;
        let mut global = self.global_metadata.clone();
        let mut metamorph = false;
        if let Some(first_ifd) = self.first_ifd() {
            let comment = first_ifd.get_str(tag::IMAGE_DESCRIPTION);

            // check for reusable proprietary tags (65000-65535),
            // which may contain additional metadata

            if level != MetadataLevel::Minimal {
                let mut tags: Vec<u16> = first_ifd
                    .entries
                    .keys()
                    .copied()
                    .filter(|&tag| tag >= 65000)
                    .collect();
                tags.sort_unstable();
                for tag in tags {
                    // Java short[] values come from BYTE entries with count > 1
                    let Some(IfdValue::Byte(b)) = first_ifd.get(tag) else {
                        continue;
                    };
                    if b.len() <= 1 {
                        continue;
                    }
                    // DataTools.stripString: drop NULs, trim
                    let mut metadata: String = String::from_utf8_lossy(b)
                        .chars()
                        .filter(|&c| c != '\0')
                        .collect::<String>()
                        .trim()
                        .to_string();
                    if metadata.contains("xml") {
                        let Some(lt) = metadata.find('<') else {
                            continue;
                        };
                        metadata = metadata[lt..].to_string();
                        let metadata = format!("<root>{}</root>", sanitize_xml(&metadata));
                        if let Some(xml_metadata) = parse_xml_metadata(&metadata) {
                            for (key, value) in xml_metadata {
                                global.insert(key.trim().to_string(), MetadataValue::String(value));
                            }
                        }
                    } else {
                        global.insert(tag.to_string(), MetadataValue::String(metadata));
                    }
                }
            }

            // check for MetaMorph-style TIFF comment
            let software = first_ifd.get_str(tag::SOFTWARE);
            metamorph = comment.is_some()
                && software.is_some_and(|software| software.contains("MetaMorph"));
        }
        for series in &mut self.series {
            // Java puts these before TiffReader's comment parsing, whose
            // keys `build_series` already stored.
            for (key, value) in &global {
                series
                    .metadata
                    .series_metadata
                    .entry(key.clone())
                    .or_insert_with(|| value.clone());
            }
            if level != MetadataLevel::Minimal {
                series.metadata.series_metadata.insert(
                    "MetaMorph".into(),
                    MetadataValue::String(if metamorph { "yes" } else { "no" }.into()),
                );
            }
        }
    }

    /// Get the embedded OME-XML string, if any.
    pub fn ome_xml_str(&self) -> Option<&str> {
        self.ome_xml.as_deref()
    }

    /// Read the Canon DNG white-balance RGB coefficients from the EXIF
    /// maker-note, returning `Some([r, g, b])` when present.
    ///
    /// This is an additive helper for [`crate::formats::extended::DNGReader`];
    /// it does not affect ordinary TIFF parsing. It ports the EXIF/maker-note
    /// traversal in `DNGReader.initStandardMetadata` (Java ~274-336):
    ///
    /// 1. follow the EXIF sub-IFD pointer (tag 34665) on the first main IFD,
    /// 2. read the `MAKER_NOTE` (tag 37500) bytes from that EXIF IFD,
    /// 3. apply Canon's offset rewrite — the last 4 bytes give an `offset`; the
    ///    trailing 8 bytes (a mini-TIFF header) move to position 0 and the body
    ///    is relocated to `offset` — then parse the resulting buffer as a TIFF,
    /// 4. read tag 16385 (`WHITE_BALANCE_RGB_COEFFS`) from the maker-note IFD.
    ///
    /// As in Java, a present-but-non-rational coefficient entry falls back to
    /// the hard-coded `{2.391381, 0.929156, 1.298254}` table; a fully absent
    /// maker-note / EXIF yields `None` (white balance is then a no-op).
    pub fn dng_white_balance(&mut self) -> Option<[f64; 3]> {
        const WHITE_BALANCE_RGB_COEFFS: u16 = 16385;
        const DEFAULT_WB: [f64; 3] = [2.391381, 0.929156, 1.298254];

        let file = self.file.as_mut()?;
        let little = file.parser.little_endian;

        // EXIF sub-IFD pointer lives on the first main IFD.
        let exif_offset = file.ifds.first()?.get_u64(super::nikon::EXIF_IFD_TAG)?;
        if exif_offset == 0 {
            return None;
        }
        let (exif_ifd, _) = file.parser.read_ifd(exif_offset).ok()?;

        // MAKER_NOTE bytes (Canon stores an offset-relative TIFF blob here).
        let maker = match exif_ifd.get(super::nikon::EXIF_MAKER_NOTE_TAG)? {
            super::ifd::IfdValue::Byte(b) | super::ifd::IfdValue::Undefined(b) => b.clone(),
            _ => return None,
        };
        let note = parse_canon_maker_note(&maker, little)?;

        let value = note.get(WHITE_BALANCE_RGB_COEFFS)?;
        if note.is_rational(WHITE_BALANCE_RGB_COEFFS) {
            let coeffs = value.as_vec_f64();
            if coeffs.len() >= 3 {
                return Some([coeffs[0], coeffs[1], coeffs[2]]);
            }
            // Java only treats a TiffRational[] as valid white balance; a short
            // rational array is not expected, so fall through to the default.
            return Some(DEFAULT_WB);
        }
        // Present but non-rational: Java uses the hard-coded default table.
        Some(DEFAULT_WB)
    }

    fn physical_layout(&self, index: usize) -> Result<Arc<IfdInfo>> {
        let mut cache = self.active_layout.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, info)) = cache.as_ref().filter(|(i, _)| *i == index) {
            return Ok(Arc::clone(info));
        }
        let file = self.file.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let ifd = file
            .ifds
            .get(index)
            .ok_or(BioFormatsError::PlaneOutOfRange(index as u32))?;
        let mut info = Self::ifd_info(ifd, file.parser.little_endian)?;
        if let Some(&reduce) = self.synthetic_jpeg2000_ifds.get(&index) {
            info.jpeg2000_reduce = reduce;
        }
        let info = Arc::new(info);
        // Nikon decoding also needs maker notes extracted from the parser.
        // Leave this layout uniquely owned so it can be populated in place.
        if info.compression != Compression::Nikon {
            *cache = Some((index, Arc::clone(&info)));
        }
        Ok(info)
    }

    /// Extract `IfdInfo` from a raw `Ifd`.
    fn ifd_info(ifd: &Ifd, _little_endian: bool) -> Result<IfdInfo> {
        let width = ifd
            .image_width()
            .ok_or_else(|| BioFormatsError::Format("IFD missing ImageWidth".into()))?;
        let height = ifd
            .image_length()
            .ok_or_else(|| BioFormatsError::Format("IFD missing ImageLength".into()))?;

        let samples_per_pixel = ifd.samples_per_pixel();
        let bps_vec = ifd.bits_per_sample();
        let bits_per_sample = bps_vec.first().copied().unwrap_or(8);

        let sample_format = ifd.get_u16(tag::SAMPLE_FORMAT).unwrap_or(1);
        if bits_per_sample == 0
            || (bits_per_sample > 32 && !(bits_per_sample == 64 && sample_format == 3))
            || (sample_format == 3 && !matches!(bits_per_sample, 16 | 24 | 32 | 64))
        {
            return Err(BioFormatsError::UnsupportedFormat(format!(
                "TIFF SampleFormat {sample_format} with {bits_per_sample} bits per sample"
            )));
        }
        let pixel_type = pixel_type_from_bps_format(bits_per_sample, sample_format);

        let photometric = ifd.photometric();
        let compression = ifd.compression();
        let planar_config = ifd.planar_configuration();
        let predictor = ifd.predictor();
        // FillOrder (tag 266); default 1 (MSB-to-LSB). 2 means bits within each
        // byte are stored LSB-to-MSB and must be reversed before decompression.
        let fill_order = ifd.get_u16(tag::FILL_ORDER).unwrap_or(1);
        // T4Options (tag 292) for Group 3 fax; default 0 = 1D coding.
        let t4_options = ifd.get_u32(tag::T4_OPTIONS).unwrap_or(0);

        let is_tiled = ifd.is_tiled();

        let (tile_width, tile_height) = if is_tiled {
            (
                ifd.tile_width().unwrap_or(0),
                ifd.tile_length().unwrap_or(0),
            )
        } else {
            (0, 0)
        };

        let rows_per_strip_present = !is_tiled && ifd.get(tag::ROWS_PER_STRIP).is_some();
        let rows_per_strip = if is_tiled {
            0
        } else {
            if rows_per_strip_present {
                ifd.get_u32(tag::ROWS_PER_STRIP).unwrap_or(0)
            } else {
                height
            }
        };

        let strip_offsets = ifd.get_vec_u64(tag::STRIP_OFFSETS);
        let mut strip_byte_counts = ifd.get_vec_u64(tag::STRIP_BYTE_COUNTS);
        if !is_tiled && strip_byte_counts.is_empty() && !strip_offsets.is_empty() {
            strip_byte_counts = synthesize_byte_counts(
                width,
                height,
                samples_per_pixel,
                planar_config,
                bits_per_sample,
                strip_offsets.len(),
            )?;
        }
        let mut tile_offsets = ifd.get_vec_u64(tag::TILE_OFFSETS);
        let mut tile_byte_counts = ifd.get_vec_u64(tag::TILE_BYTE_COUNTS);
        if is_tiled {
            if tile_offsets.is_empty() {
                tile_offsets = strip_offsets.clone();
            }
            if tile_byte_counts.is_empty() {
                tile_byte_counts = strip_byte_counts.clone();
            }
            if tile_byte_counts.is_empty() && !tile_offsets.is_empty() {
                tile_byte_counts = synthesize_byte_counts(
                    width,
                    height,
                    samples_per_pixel,
                    planar_config,
                    bits_per_sample,
                    tile_offsets.len(),
                )?;
            }
        }
        validate_tiff_storage(
            width,
            height,
            samples_per_pixel,
            planar_config,
            is_tiled,
            tile_width,
            tile_height,
            rows_per_strip,
            &strip_offsets,
            &strip_byte_counts,
            &tile_offsets,
            &tile_byte_counts,
        )?;

        // JPEG tables (tag 347)
        let jpeg_tables = ifd.get(tag::JPEG_TABLES).and_then(|v| match v {
            IfdValue::Undefined(b) | IfdValue::Byte(b) => Some(b.clone()),
            _ => None,
        });

        // Hamamatsu NDPI restart-marker offsets (tag 65426 low, 65432 high). Used
        // to window a giant single-strip JPEG level without reading the whole
        // strip. Mirrors NDPIReader.getMarkers (NDPIReader.java:891-921).
        const NDPI_MARKER_TAG: u16 = 65426;
        const NDPI_MARKER_HIGH_BYTES: u16 = 65432;
        let ndpi_restart_markers = ifd.get(NDPI_MARKER_TAG).map(|v| {
            let mut offsets = v.as_vec_u64();
            let high = ifd.get_vec_u64(NDPI_MARKER_HIGH_BYTES);
            let mut previous = 0u64;
            for (i, offset) in offsets.iter_mut().enumerate() {
                if let Some(word) = high.get(i) {
                    *offset = (*offset & 0xffff_ffff) | (word << 32);
                } else if *offset <= u32::MAX as u64 {
                    // Without high words, carry across every 4 GiB wrap.
                    *offset |= previous & !0xffff_ffff;
                    if *offset < previous {
                        *offset = offset.saturating_add(1u64 << 32);
                    }
                }
                previous = *offset;
            }
            offsets
        });

        let subsampling = ifd.get_vec_u16(tag::YCBCR_SUBSAMPLING);
        let ycbcr_subsampling = (
            subsampling.first().copied().unwrap_or(2).max(1),
            subsampling.get(1).copied().unwrap_or(2).max(1),
        );
        let coefficients = ifd
            .get(tag::YCBCR_COEFFICIENTS)
            .and_then(|v| v.as_vec_f32())
            .filter(|v| v.len() >= 3)
            .map(|v| (v[0], v[1], v[2]))
            .unwrap_or((0.299, 0.587, 0.114));
        let ycbcr_reference_black_white = ifd
            .get_vec_f64(tag::REFERENCE_BLACK_WHITE)
            .get(0..6)
            .map(|v| {
                [
                    v[0] as f32,
                    v[1] as f32,
                    v[2] as f32,
                    v[3] as f32,
                    v[4] as f32,
                    v[5] as f32,
                ]
            });

        let contiguous_strip_end = if !is_tiled
            && planar_config == 1
            && compression == Compression::None
            && bits_per_sample.is_multiple_of(8)
        {
            // Adjacent offsets alone are insufficient. Padded or short
            // interior strips must retain their individual row boundaries.
            let expected = u64::from(width)
                .checked_mul(u64::from(samples_per_pixel))
                .and_then(|n| n.checked_mul(u64::from(bits_per_sample / 8)))
                .and_then(|n| n.checked_mul(u64::from(rows_per_strip)));
            strip_offsets
                .iter()
                .zip(&strip_byte_counts)
                .enumerate()
                .try_fold(strip_offsets[0], |end, (i, (&offset, &count))| {
                    if offset == end && (i + 1 == strip_offsets.len() || Some(count) == expected) {
                        end.checked_add(count)
                    } else {
                        None
                    }
                })
        } else {
            None
        };

        Ok(IfdInfo {
            sample_format,
            width,
            height,
            samples_per_pixel,
            bits_per_sample,
            pixel_type,
            compression,
            photometric,
            planar_config,
            predictor,
            fill_order,
            t4_options,
            is_tiled,
            tile_width,
            tile_height,
            rows_per_strip,
            rows_per_strip_present,
            strip_offsets,
            strip_byte_counts,
            contiguous_strip_end,
            tile_offsets,
            tile_byte_counts,
            jpeg_tables,
            ycbcr_subsampling,
            ycbcr_coefficients: coefficients,
            ycbcr_reference_black_white,
            nikon_compression_options: None,
            jpeg2000_reduce: 0,
            ndpi_restart_markers,
            jpeg_index: Default::default(),
        })
    }

    /// Build `TiffSeries` list from parsed IFDs.
    /// Heuristic: IFDs with the same (width, height, spp, bps) form one series.
    fn build_series(
        ifds: &[Ifd],
        little_endian: bool,
        thumbnail_ifds_hidden: bool,
        level: crate::common::metadata::MetadataLevel,
    ) -> Vec<TiffSeries> {
        use crate::common::metadata::ImageMetadata;

        // Parse infos for all IFDs (skip ones that fail). MinimalTiffReader:
        // `if (subfileType != 1 || allIFDs.size() <= 1) ifds.add(ifd); else
        // thumbnailIFDs.add(ifd);` Java then fails with an empty IFD list
        // when every directory is a thumbnail; those stay visible here.
        let thumbnail_ifds_hidden = thumbnail_ifds_hidden
            && ifds
                .iter()
                .any(|ifd| ifd.get_u32(tag::NEW_SUBFILE_TYPE) != Some(1));
        let infos: Vec<(usize, IfdInfo)> = ifds
            .iter()
            .enumerate()
            .filter(|(_, ifd)| {
                !thumbnail_ifds_hidden
                    || ifds.len() <= 1
                    || ifd.get_u32(tag::NEW_SUBFILE_TYPE) != Some(1)
            })
            .filter_map(|(i, ifd)| {
                Self::ifd_info(ifd, little_endian)
                    .ok()
                    .map(|info| (i, info))
            })
            .collect();

        if infos.is_empty() {
            return vec![];
        }

        // Group consecutive full-resolution IFDs with matching dimensions.
        // Plain Bio-Formats TIFF maps pages onto T (XYCZT), not Z. Reduced
        // images (NewSubfileType bit 0) are thumbnails/sub-resolutions, so they
        // must not be folded into a normal full-resolution series.
        let mut groups: Vec<Vec<(usize, &IfdInfo)>> = Vec::new();
        if thumbnail_ifds_hidden {
            // Java MinimalTiffReader.initFile (canSeparateSeries): one series
            // of all main IFDs, unless any IFD's width, length or pixel type
            // differs from the first; then every IFD is its own series.
            // Java IFD.getPixelType rounds 1-bit samples up to UINT8.
            let java_pixel_type = |info: &IfdInfo| match info.pixel_type {
                crate::common::pixel_type::PixelType::Bit => {
                    crate::common::pixel_type::PixelType::Uint8
                }
                pixel_type => pixel_type,
            };
            let first = &infos[0].1;
            let separate_series = infos.iter().any(|(_, info)| {
                info.width != first.width
                    || info.height != first.height
                    || java_pixel_type(info) != java_pixel_type(first)
            });
            if separate_series {
                groups = infos.iter().map(|(idx, info)| vec![(*idx, info)]).collect();
            } else {
                groups.push(infos.iter().map(|(idx, info)| (*idx, info)).collect());
            }
        }
        for (idx, info) in infos.iter().filter(|_| !thumbnail_ifds_hidden) {
            if ifds
                .get(*idx)
                .and_then(|ifd| ifd.get_u32(tag::NEW_SUBFILE_TYPE))
                .is_some_and(|v| v & 1 != 0)
            {
                groups.push(vec![(*idx, info)]);
                continue;
            }
            if let Some(last) = groups.last_mut() {
                let prev = last.last().unwrap().1;
                let prev_idx = last.last().unwrap().0;
                let prev_reduced = ifds
                    .get(prev_idx)
                    .and_then(|ifd| ifd.get_u32(tag::NEW_SUBFILE_TYPE))
                    .is_some_and(|v| v & 1 != 0);
                if !prev_reduced
                    && prev.width == info.width
                    && prev.height == info.height
                    && prev.samples_per_pixel == info.samples_per_pixel
                    && prev.bits_per_sample == info.bits_per_sample
                    && prev.sample_format == info.sample_format
                    && prev.photometric == info.photometric
                    && prev.planar_config == info.planar_config
                {
                    last.push((*idx, info));
                    continue;
                }
            }
            groups.push(vec![(*idx, info)]);
        }

        groups
            .into_iter()
            .map(|group| {
                let ifd_indices: Vec<usize> = group.iter().map(|(i, _)| *i).collect();
                let info = group[0].1;
                let reduced = ifds
                    .get(ifd_indices[0])
                    .and_then(|ifd| ifd.get_u32(tag::NEW_SUBFILE_TYPE))
                    .is_some_and(|v| v & 1 != 0);

                let is_rgb = info.samples_per_pixel > 1 || info.photometric == Photometric::Rgb;
                let lookup_table = ifd_palette(&ifds[ifd_indices[0]]);
                let is_indexed = lookup_table.is_some();
                let size_c = if is_rgb {
                    info.samples_per_pixel as u32
                } else {
                    1
                };

                let image_count = ifd_indices.len() as u32;
                let mut meta = ImageMetadata {
                    size_x: info.width,
                    size_y: info.height,
                    size_z: 1,
                    size_c,
                    size_t: image_count,
                    pixel_type: info.pixel_type,
                    bits_per_pixel: (info.bits_per_sample),
                    image_count,
                    dimension_order: crate::common::metadata::DimensionOrder::XYCZT,
                    is_rgb,
                    is_interleaved: is_rgb && is_interleaved_rgb(info),
                    is_indexed,
                    is_little_endian: little_endian,
                    resolution_count: 1,
                    thumbnail: reduced,
                    false_color: true,
                    series_metadata: HashMap::new(),
                    lookup_table,
                    modulo_z: None,
                    modulo_c: None,
                    modulo_t: None,
                };
                // BaseTiffReader.initMetadataStore: the pixel size from the
                // first IFD's resolution tags, in the unit named by the
                // comment's `unit=` unless RESOLUTION_UNIT says cm.
                if let Some(first_ifd) = ifds.get(ifd_indices[0]) {
                    let pix_x = first_ifd.get_x_resolution();
                    let pix_y = first_ifd.get_y_resolution();
                    let mut unit = None;
                    // "3" indicates cm
                    if first_ifd.get_u16(crate::tiff::ifd::tag::RESOLUTION_UNIT) != Some(3) {
                        unit = get_resolution_unit_from_comment(first_ifd);
                    }
                    for (axis, size) in [("X", pix_x), ("Y", pix_y)] {
                        if let Some((value, unit)) =
                            crate::common::ome_metadata::get_physical_size(size, unit)
                        {
                            meta.series_metadata.insert(
                                format!("PhysicalSize{axis}"),
                                crate::common::metadata::MetadataValue::Float(value),
                            );
                            if let Some(unit) = unit {
                                meta.series_metadata.insert(
                                    format!("PhysicalSize{axis}Unit"),
                                    crate::common::metadata::MetadataValue::String(unit),
                                );
                            }
                        }
                    }
                }

                // Pixel layout and metadata have separate lifetimes.
                // Keep large OME descriptions out of the active layout.
                let description = ifds[ifd_indices[0]].get_str(tag::IMAGE_DESCRIPTION);
                if let Some(desc) = description {
                    meta.series_metadata.insert(
                        "ImageDescription".into(),
                        crate::common::metadata::MetadataValue::String(desc.to_owned()),
                    );
                }

                // ImageJ-style TIFF comment parsing (Java TiffReader.parseCommentImageJ
                // + populateMetadataStoreImageJ). Java checks both the first and last
                // IFD's comment; mirror that here, including Java's Z/C/T reshape
                // when the ImageJ axes match the number of IFDs.
                let comment = description.filter(|c| check_comment_imagej(c)).or_else(|| {
                    group
                        .last()
                        .and_then(|(i, _)| ifds[*i].get_str(tag::IMAGE_DESCRIPTION))
                        .filter(|c| check_comment_imagej(c))
                });
                if let Some(comment) = comment {
                    if level == crate::common::metadata::MetadataLevel::Minimal {
                        // Java's put() drops the original-metadata keys at
                        // MINIMUM; the metadata-store values remain.
                        let mut parsed = HashMap::new();
                        parse_comment_imagej(comment, &mut parsed);
                        for key in ["description", "PhysicalSizeZ", "TimeIncrement"] {
                            if let Some(value) = parsed.remove(key) {
                                meta.series_metadata.insert(key.into(), value);
                            }
                        }
                    } else {
                        parse_comment_imagej(comment, &mut meta.series_metadata);
                    }
                    apply_imagej_dimensions(comment, &mut meta);
                }
                // TiffReader.initStandardMetadata: MetaMorph-style comments
                // (SOFTWARE mentions MetaMorph), else INI-style generic
                // comments. initMetadataStore stores the parsed description
                // with "\n" -> "; "; without one, BaseTiffReader stores the
                // raw first-IFD comment. Only the generic TIFF entry points
                // (which also hide thumbnails, like Java TiffReader) do this:
                // vendor wrappers built on this reader are Java
                // BaseTiffReader subclasses without TiffReader's parsing,
                // and OME-XML comments belong to OMETiffReader.
                // Java parses these and stores either description only when
                // the metadata level is not MINIMUM.
                if comment.is_none()
                    && thumbnail_ifds_hidden
                    && level != crate::common::metadata::MetadataLevel::Minimal
                    && !description.is_some_and(is_ome_xml_description)
                {
                    let software = ifds[ifd_indices[0]].get_str(tag::SOFTWARE);
                    let parsed = description.and_then(|description| {
                        if software.is_some_and(|software| software.contains("MetaMorph")) {
                            parse_comment_metamorph(description, &mut meta.series_metadata)
                        } else {
                            parse_comment_generic(description, &mut meta.series_metadata)
                        }
                    });
                    if let Some(value) = parsed
                        .map(|parsed| parsed.replace('\n', "; "))
                        .or(description.map(str::to_string))
                    {
                        meta.series_metadata.insert(
                            "description".into(),
                            crate::common::metadata::MetadataValue::String(value),
                        );
                    }
                }

                TiffSeries {
                    ifd_indices,
                    plane_ifd_indices: Vec::new(),
                    metadata: meta,
                    sub_resolutions: Vec::new(),
                    external_planes: Vec::new(),
                    ome_image_index: None,
                }
            })
            .collect()
    }

    fn build_ome_series(
        ifds: &[Ifd],
        xml: &str,
        little_endian: bool,
        base_dir: Option<&Path>,
        current_path: Option<&Path>,
    ) -> Result<Option<Vec<TiffSeries>>> {
        let images = parse_ome_tiff_images(xml);
        if images.is_empty() {
            return Ok(None);
        }

        // Core metadata needs only Modulo annotations. Defer allocation
        // of channels, planes, ROIs and instruments until ome_metadata().
        let modulo_images = xml.contains("ModuloAlong").then(|| {
            (
                start_tag_positions(xml, "Image"),
                crate::common::ome_metadata::ModuloIndex::new(xml),
            )
        });
        let current_uuid = ome_root_uuid(xml);
        let files = CompanionPaths::new(&images, base_dir, current_path, current_uuid.as_deref())?;
        // OMETiffReader checks the entire dataset. Even a local-only image
        // can share its file with unrelated images in a multi-file acquisition.
        let local_only = files.by_name.values().all(Option::is_none);

        let mut layouts = Vec::new();
        for image in &images {
            if image.tiff_data.iter().any(|td| td.plane_count == Some(0)) {
                continue;
            }
            let mut image_count = image
                .size_z
                .saturating_mul(image.effective_c)
                .saturating_mul(image.size_t);
            if image_count == 0 {
                continue;
            }

            let companions: Vec<_> = image
                .tiff_data
                .iter()
                .map(|td| files.for_plane(td))
                .collect();
            // If all the referenced ranges together cannot cover the
            // declaration, take the single-file fallback below before
            // allocating by SizeZ*C*T. Count repeated references separately.
            let insufficient_ranges = local_only
                && !ifds.is_empty()
                && image_count as usize > ifds.len()
                && image.tiff_data.iter().fold(0usize, |total, td| {
                    let available = ifds.len().saturating_sub(td.ifd);
                    total.saturating_add(available.min(td.plane_count.unwrap_or(available)))
                }) < image_count as usize;
            let (mut plane_map, mut external_planes) = if insufficient_ranges {
                (Vec::new(), Vec::new())
            } else {
                build_ome_plane_maps(image, ifds.len(), &companions)?
            };
            // Fall back to sequential mapping only when neither a local IFD nor a
            // companion was resolved for any plane.
            if local_only && plane_map.iter().all(Option::is_none) {
                for (i, slot) in plane_map.iter_mut().enumerate() {
                    if i < ifds.len() {
                        *slot = Some(i);
                    }
                }
            }
            let valid_planes = plane_map.iter().filter(|p| p.is_some()).count()
                + external_planes.iter().filter(|p| p.is_some()).count();
            if valid_planes < image_count as usize && local_only && !ifds.is_empty() {
                // Java OMETiffReader.initFile falls back to TiffReader to
                // determine plane count when a single-file OME-TIFF has missing
                // TiffData mappings. That makes malformed "declared many,
                // stored one" files readable as their physical TIFF planes.
                plane_map = (0..ifds.len()).map(Some).collect();
                external_planes.clear();
                image_count = ifds.len() as u32;
            }

            // The first logical plane supplies the layout and palette, even
            // when a later plane happens to live in the current TIFF.
            let first_external = external_planes
                .iter()
                .zip(&plane_map)
                .take_while(|(_, local)| local.is_none())
                .find_map(|(external, _)| external.clone());
            // Only keep the external-plane vector if it actually references a
            // companion file; otherwise leave it empty (pure single-file case).
            let external_planes = if external_planes.iter().any(Option::is_some) {
                external_planes
            } else {
                Vec::new()
            };

            layouts.push((
                first_external,
                image,
                image_count,
                plane_map,
                external_planes,
            ));
        }

        // Alternating three or more files would evict each companion before
        // its next use and reparse its full IFD chain for every image.
        layouts.sort_by(|a, b| {
            a.0.as_ref()
                .map(|p| &p.path)
                .cmp(&b.0.as_ref().map(|p| &p.path))
        });
        let mut layout_files = CompanionFiles::default();
        let mut series = Vec::with_capacity(layouts.len());
        for (first_external, image, image_count, plane_map, external_planes) in layouts {
            let image_idx = image.xml_index;
            let ifd_indices: Vec<usize> = plane_map.iter().filter_map(|&idx| idx).collect();
            let mut series_le = little_endian;
            let mut lookup_table = None;
            let first_info = if let Some(plane) = first_external {
                let tf = layout_files.get(&plane.path)?;
                // Mixed stacks normalize external planes to local byte order.
                if ifd_indices.is_empty() {
                    series_le = tf.parser.little_endian;
                }
                let first = tf.ifds.get(plane.ifd);
                lookup_table = first.and_then(ifd_palette);
                first
                    .map(|ifd| Self::ifd_info(ifd, tf.parser.little_endian))
                    .transpose()?
            } else if let Some(ifd) = ifd_indices.first().and_then(|&idx| ifds.get(idx)) {
                lookup_table = ifd_palette(ifd);
                Some(Self::ifd_info(ifd, little_endian)?)
            } else {
                None
            };

            // Layout hints: from a resolved IFD if available, else inferred from
            // the OME-XML pixel type / channel layout.
            // Java OMETiffReader.initFile:1212 sets `m.rgb = samples > 1 ||
            // photo == RGB`, where `samples` is the OME-XML Channel SamplesPerPixel
            // and `photo` is the first IFD's photometric interpretation. This is
            // broader than the generic TIFF rule (spp >= 3 && photo in {RGB,YCbCr}).
            let ifd_samples_per_pixel = first_info
                .as_ref()
                .map(|info| u32::from(info.samples_per_pixel))
                .unwrap_or(1)
                .max(1);
            let samples_per_pixel = image.samples_per_pixel.max(ifd_samples_per_pixel);
            let adjusted_samples = samples_per_pixel != image.samples_per_pixel;
            let mut reconciled_size_c = image.size_c.max(1);
            if (samples_per_pixel != reconciled_size_c
                && samples_per_pixel % reconciled_size_c != 0
                && reconciled_size_c % samples_per_pixel != 0)
                || reconciled_size_c == 1
                || adjusted_samples
            {
                reconciled_size_c = reconciled_size_c.saturating_mul(samples_per_pixel).max(1);
            }
            let (pixel_type, bits_per_pixel) = match &first_info {
                Some(info)
                    if info.pixel_type != image.pixel_type
                        || usize::from(info.bits_per_sample.div_ceil(8))
                            != image.pixel_type.bytes_per_sample() =>
                {
                    (info.pixel_type, info.bits_per_sample as u8)
                }
                _ => (image.pixel_type, image.bits_per_pixel),
            };

            let (is_rgb, is_interleaved, is_indexed, lookup_table) = match &first_info {
                Some(info) => (
                    samples_per_pixel > 1 || info.photometric == Photometric::Rgb,
                    if samples_per_pixel > 1 {
                        false
                    } else if image.samples_per_pixel <= 1 {
                        false
                    } else {
                        is_interleaved_rgb(info)
                    },
                    lookup_table.is_some(),
                    lookup_table,
                ),
                None => (
                    samples_per_pixel > 1 || image.effective_c < reconciled_size_c,
                    false,
                    false,
                    None,
                ),
            };

            let mut meta = crate::common::metadata::ImageMetadata {
                size_x: image.size_x,
                size_y: image.size_y,
                size_z: image.size_z,
                size_c: reconciled_size_c,
                size_t: image.size_t,
                pixel_type,
                bits_per_pixel: bits_per_pixel.into(),
                image_count,
                dimension_order: image.dimension_order,
                is_rgb,
                is_interleaved,
                is_indexed,
                is_little_endian: series_le,
                resolution_count: 1,
                thumbnail: false,
                false_color: true,
                series_metadata: HashMap::new(),
                lookup_table,
                modulo_z: None,
                modulo_c: None,
                modulo_t: None,
            };
            // Propagate Modulo annotations parsed from the OME-XML (Java
            // OMETiffReader.initFile sets m.moduloZ/C/T per image).
            if let Some((start, modulo)) = modulo_images.as_ref().and_then(|(positions, modulo)| {
                positions.get(image_idx).map(|&start| (start, modulo))
            }) {
                let end = matching_end_tag_start(xml, start, "Image").unwrap_or(xml.len());
                let scope = &xml[start..end];
                [meta.modulo_z, meta.modulo_c, meta.modulo_t] = modulo.for_image(scope);
            }
            if meta
                .size_z
                .saturating_mul(meta.size_t)
                .saturating_mul(meta.size_c)
                > meta.image_count
                && !meta.is_rgb
            {
                if meta.size_z == meta.image_count {
                    meta.size_t = 1;
                    meta.size_c = 1;
                } else if meta.size_t == meta.image_count {
                    meta.size_z = 1;
                    meta.size_c = 1;
                } else if meta.size_c == meta.image_count {
                    meta.size_t = 1;
                    meta.size_z = 1;
                }
            }
            // Java OMETiffReader.initFile collapses singleton images after core
            // metadata population: one plane is always Z=1/T=1, and non-RGB is
            // C=1 even if the OME-XML declares larger unused dimensions.
            if meta.image_count == 1 {
                meta.size_z = 1;
                if !meta.is_rgb {
                    meta.size_c = 1;
                }
                meta.size_t = 1;
            }
            series.push(TiffSeries {
                ome_image_index: Some(image_idx),
                ifd_indices,
                plane_ifd_indices: plane_map,
                metadata: meta,
                sub_resolutions: Vec::new(),
                external_planes,
            });
        }

        series.sort_unstable_by_key(|s| s.ome_image_index);
        if let Some(first) = series.first_mut() {
            Self::describe_all(std::slice::from_mut(first), Some(xml));
        }
        Ok(Some(series))
    }

    /// Parse SubIFD chains for pyramid support.
    /// For each series, collect each main plane's SUB_IFD tag (330) and
    /// transpose those per-plane offsets into per-resolution plane lists.
    fn parse_sub_ifds(&mut self) -> Result<()> {
        if self
            .series
            .first()
            .is_some_and(|s| s.ome_image_index.is_some())
        {
            self.described_series = Some(Default::default());
        }
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;

        // A logical stack can interleave many files across channels and
        // series. Visit each companion once, retaining the logical indices
        // for transposing levels. Local-only stacks need no per-plane plan.
        let mut external = Vec::new();
        let mut slots = vec![Vec::<Vec<Option<usize>>>::new(); self.series.len()];
        for (si, series) in self.series.iter().enumerate() {
            for (pi, plane) in series.external_planes.iter().enumerate() {
                if let Some(plane) = plane {
                    external.push((&plane.path, si, pi));
                }
            }
        }
        external.sort_unstable();
        let count = |series: &TiffSeries| {
            if series.plane_ifd_indices.is_empty() {
                series.ifd_indices.len()
            } else {
                series.plane_ifd_indices.len()
            }
        };
        let local = self.series.iter().enumerate().flat_map(|(si, series)| {
            (0..count(series))
                .filter(move |&i| series.external_planes.get(i).is_none_or(Option::is_none))
                .map(move |i| (si, i))
        });
        let mut companions = CompanionFiles::default();
        // A shared physical plane may appear in several logical images.
        // Reuse its SubIFDs within this file, never across companion paths.
        let mut active_path = None;
        let mut sub_indices = HashMap::new();
        for (si, plane_idx) in local.chain(external.into_iter().map(|(_, si, pi)| (si, pi))) {
            let series = &self.series[si];
            let sub_res_slots = &mut slots[si];
            let plane_count = count(series);
            let ext = series
                .external_planes
                .get(plane_idx)
                .and_then(Option::as_ref);
            let mut companion = None;
            let parent = if let Some(plane) = ext {
                if active_path != Some(&plane.path) {
                    active_path = Some(&plane.path);
                    sub_indices.clear();
                }
                companion
                    .insert(companions.get(&plane.path)?)
                    .ifds
                    .get(plane.ifd)
            } else if series.plane_ifd_indices.is_empty() {
                file.ifds.get(series.ifd_indices[plane_idx])
            } else {
                series.plane_ifd_indices[plane_idx].and_then(|idx| file.ifds.get(idx))
            };
            let Some(parent) = parent else {
                continue;
            };
            let offsets = parent.get_vec_u64(tag::SUB_IFD);
            for (level_idx, offset) in offsets.into_iter().enumerate() {
                // A null SubIFD pointer is an absent level, not a directory
                // starting in the TIFF header.
                if offset == 0 {
                    continue;
                }
                while sub_res_slots.len() <= level_idx {
                    sub_res_slots.push(vec![None; plane_count]);
                }
                if let Some(&idx) = sub_indices.get(&offset) {
                    sub_res_slots[level_idx][plane_idx] = Some(idx);
                    continue;
                }
                let parser = if let Some(tf) = &mut companion {
                    &mut tf.parser
                } else {
                    &mut file.parser
                };
                let (sub_ifd, _next) = parser.read_sub_ifd(offset)?;
                // Verify the sub-IFD is a valid image (has width/height).
                if sub_ifd.image_width().unwrap_or(0) == 0
                    || sub_ifd.image_length().unwrap_or(0) == 0
                {
                    continue;
                }
                let sub_idx = file.ifds.len();
                if let Some(plane) = ext {
                    self.external_sub_ifds.insert(
                        sub_idx,
                        ExternalPlane {
                            sub_offset: Some(offset),
                            ..plane.clone()
                        },
                    );
                }
                file.ifds.push(sub_ifd);
                sub_indices.insert(offset, sub_idx);
                sub_res_slots[level_idx][plane_idx] = Some(sub_idx);
            }
        }

        for (series, sub_res_slots) in self.series.iter_mut().zip(slots) {
            let sub_res_levels: Vec<Vec<usize>> = sub_res_slots
                .into_iter()
                .filter_map(|level| level.into_iter().collect::<Option<Vec<_>>>())
                // Level metadata and region validation use one grid for
                // the entire logical stack, even across companion files.
                .filter(|level| {
                    let dimensions = |&idx: &usize| {
                        let ifd = &file.ifds[idx];
                        (ifd.image_width(), ifd.image_length())
                    };
                    let mut grids = level.iter().map(dimensions);
                    grids
                        .next()
                        .is_some_and(|first| grids.all(|grid| grid == first))
                })
                .collect();

            if !sub_res_levels.is_empty() {
                series.sub_resolutions = sub_res_levels;
                series.metadata.resolution_count = 1 + series.sub_resolutions.len() as u32;
            }
        }
        Ok(())
    }

    fn synthesize_jpeg2000_sub_ifds(&mut self) -> Result<()> {
        if self.no_subresolutions {
            return Ok(());
        }
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let mut layout_by_ifd = HashMap::new();
        // Different OME images can reference the same physical page.
        // Share each accepted level, including its potentially large XML.
        let mut published = HashMap::new();
        for series_index in 0..self.series.len() {
            if !self.series[series_index].sub_resolutions.is_empty()
                || !self.series[series_index].external_planes.is_empty()
            {
                continue;
            }
            let plane_map = &self.series[series_index].plane_ifd_indices;
            let main_planes: Vec<usize> = if !plane_map.is_empty() {
                // As with physical SubIFDs, a level must preserve every
                // logical plane. Dropping holes shifts subsequent channels.
                let Some(planes) = plane_map.iter().copied().collect::<Option<Vec<_>>>() else {
                    continue;
                };
                planes
            } else {
                self.series[series_index].ifd_indices.clone()
            };
            // Same-size pages can use different compression or decomposition
            // depths. A synthetic level must be readable on every plane.
            if main_planes.is_empty()
                || main_planes.iter().any(|&i| {
                    file.ifds
                        .get(i)
                        .is_none_or(|ifd| ifd.compression() != Compression::Jpeg2000)
                })
            {
                continue;
            }
            let mut levels = u8::MAX;
            for &idx in &main_planes {
                let layout = match layout_by_ifd.entry(idx) {
                    std::collections::hash_map::Entry::Occupied(e) => *e.get(),
                    std::collections::hash_map::Entry::Vacant(e) => *e.insert(
                        jpeg2000_layout_from_tiff_ifd(&mut file.parser.reader, &file.ifds[idx])?
                            .unwrap_or_default(),
                    ),
                };
                levels = levels.min(layout.levels);
                if levels == 0 {
                    break;
                }
            }
            if levels == 0 {
                continue;
            }

            let mut sub_levels = Vec::new();
            for reduce in 1..=levels {
                let mut this_level = Vec::with_capacity(main_planes.len());
                let mut dimensions = None;
                let mut by_source = HashMap::new();
                let mut pending = Vec::new();
                for &source_ifd in &main_planes {
                    // OME can alias the same physical page many times.
                    if let Some(&idx) = by_source.get(&source_ifd) {
                        this_level.push(idx);
                        continue;
                    }
                    let source = &file.ifds[source_ifd];
                    let layout = layout_by_ifd[&source_ifd];
                    let w = source.image_width().unwrap_or(1);
                    let h = source.image_length().unwrap_or(1);
                    let tw = source.tile_width().unwrap_or(w);
                    let th = if source.is_tiled() {
                        source.tile_length().unwrap_or(h)
                    } else {
                        source.get_u32(tag::ROWS_PER_STRIP).unwrap_or(h).min(h)
                    };
                    let (width, tile_width) = reduced_grid(w, tw, layout.x0, reduce);
                    let (height, tile_height) = reduced_grid(h, th, layout.y0, reduce);

                    // Independent odd-sized strips can yield different reduced
                    // heights even if all full-resolution planes have equal size.
                    // Publish only levels with a common grid for every plane.
                    if *dimensions.get_or_insert((width, height)) != (width, height) {
                        break;
                    }
                    if let Some(&idx) = published.get(&(source_ifd, reduce)) {
                        this_level.push(idx);
                        continue;
                    }
                    let mut synthetic = source.clone();
                    synthetic
                        .entries
                        .insert(tag::IMAGE_WIDTH, IfdValue::Long(vec![width]));
                    synthetic
                        .entries
                        .insert(tag::IMAGE_LENGTH, IfdValue::Long(vec![height]));
                    if synthetic.is_tiled() {
                        synthetic
                            .entries
                            .insert(tag::TILE_WIDTH, IfdValue::Long(vec![tile_width]));
                        synthetic
                            .entries
                            .insert(tag::TILE_LENGTH, IfdValue::Long(vec![tile_height]));
                    } else {
                        synthetic
                            .entries
                            .insert(tag::ROWS_PER_STRIP, IfdValue::Long(vec![tile_height]));
                    }
                    let synthetic_idx = file.ifds.len() + pending.len();
                    pending.push(synthetic);
                    by_source.insert(source_ifd, synthetic_idx);
                    this_level.push(synthetic_idx);
                }
                if this_level.len() == main_planes.len() {
                    if series_index + 1 < self.series.len() {
                        published
                            .extend(by_source.into_iter().map(|(src, idx)| ((src, reduce), idx)));
                    }
                    for synthetic in pending {
                        self.synthetic_jpeg2000_ifds
                            .insert(file.ifds.len(), reduce as u32);
                        file.ifds.push(synthetic);
                    }
                    sub_levels.push(this_level);
                }
            }
            if !sub_levels.is_empty() {
                let series = &mut self.series[series_index];
                series.sub_resolutions = sub_levels;
                series.metadata.resolution_count = 1 + series.sub_resolutions.len() as u32;
            }
        }
        Ok(())
    }

    fn add_nikon_raw_sub_ifd_series(&mut self) -> Result<()> {
        let file = self.file.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let little_endian = file.parser.little_endian;
        // Most files have no Nikon compression. Only build a membership
        // index if needed, and avoid a linear search per IFD on deep stacks.
        let mut nikon = file
            .ifds
            .iter()
            .enumerate()
            .filter(|(_, ifd)| ifd.compression() == Compression::Nikon)
            .peekable();
        if nikon.peek().is_none() {
            return Ok(());
        }
        let mut assigned_ifds = vec![false; file.ifds.len()];
        for series in &self.series {
            for &idx in series
                .ifd_indices
                .iter()
                .chain(series.plane_ifd_indices.iter().flatten())
            {
                if let Some(slot) = assigned_ifds.get_mut(idx) {
                    *slot = true;
                }
            }
        }

        let mut raw_series = Vec::new();
        for (ifd_index, ifd) in nikon {
            if assigned_ifds[ifd_index] {
                continue;
            }
            let info = Self::ifd_info(ifd, little_endian)?;
            let mut series = Self::single_ifd_series(ifd_index, ifd, &info, little_endian);
            series.metadata.series_metadata.insert(
                "NikonRawSubIFD".into(),
                crate::common::metadata::MetadataValue::Bool(true),
            );
            raw_series.push(series);
        }

        self.series.extend(raw_series);
        Ok(())
    }

    /// Re-group the main IFD chain into Aperio SVS series, mirroring
    /// `SVSReader.java`. The largest IFDs become the resolution levels of a
    /// single pyramid series; label/macro images become trailing extra series.
    ///
    /// Classification follows SVSReader: an IFD with no ImageDescription comment
    /// is assigned to label, then macro. An IFD whose comment contains "label"
    /// or "macro" is tagged accordingly. Otherwise, if NewSubfileType != 0 and
    /// neither label nor macro has been found yet, it is treated as label/macro.
    /// Resolution levels with a pixel type differing from the full-resolution
    /// image are dropped (as in SVSReader).
    pub fn regroup_as_svs_pyramid(&mut self) -> Result<()> {
        let little_endian = self.is_little_endian();

        // Collect the main IFD chain in order. The generic TIFF reader may have
        // already grouped consecutive same-sized IFDs into one series (for an
        // SVS Z-stack), so keep every main IFD rather than only the first IFD of
        // each pre-existing series.
        let main_ifds: Vec<usize> = self
            .series
            .iter()
            .flat_map(|s| s.ifd_indices.iter().copied())
            .collect();
        if main_ifds.len() <= 1 {
            return Ok(());
        }

        let file = self.file.as_ref().ok_or(BioFormatsError::NotInitialized)?;

        let mut label_index: Option<usize> = None;
        let mut macro_index: Option<usize> = None;
        for (i, &ifd_idx) in main_ifds.iter().enumerate() {
            let ifd = &file.ifds[ifd_idx];
            let comment = ifd.get_str(tag::IMAGE_DESCRIPTION);
            let subfile_type = ifd.get_u32(tag::NEW_SUBFILE_TYPE).unwrap_or(0);

            match comment {
                None => {
                    if label_index.is_none() {
                        label_index = Some(i);
                    } else if macro_index.is_none() {
                        macro_index = Some(i);
                    }
                    continue;
                }
                Some(comment) => {
                    let mut found_label = false;
                    let mut found_macro = false;
                    // Java only checks tokens without '=' for label/macro names.
                    for line in comment.split('\n') {
                        for tok in line.split('|') {
                            if tok.contains('=') {
                                continue;
                            }
                            let t = tok.to_ascii_lowercase();
                            if t.contains("label") {
                                label_index = Some(i);
                                found_label = true;
                            } else if t.contains("macro") {
                                macro_index = Some(i);
                                found_macro = true;
                            }
                        }
                    }
                    if !found_label && !found_macro && subfile_type != 0 {
                        if label_index.is_none() {
                            label_index = Some(i);
                        } else if macro_index.is_none() {
                            macro_index = Some(i);
                        }
                    }
                }
            }
        }

        // Resolution images are the main IFDs that are NOT label/macro, in order.
        let extra: Vec<usize> = [label_index, macro_index].into_iter().flatten().collect();
        let resolution_positions: Vec<usize> = (0..main_ifds.len())
            .filter(|i| !extra.contains(i))
            .collect();
        if resolution_positions.is_empty() {
            return Ok(());
        }

        // Group pyramid IFDs by layout. Java's SVSReader uses OffsetZ/TotalDepth
        // to make each resolution carry all focal planes; grouping by dimensions
        // preserves that behavior for both simple Z-stacks and interleaved
        // pyramid/Z layouts while keeping the original IFD order within a level.
        let full_ifd_idx = main_ifds[resolution_positions[0]];
        let full_info = Self::ifd_info(&file.ifds[full_ifd_idx], little_endian)?;
        let mut levels: Vec<(u32, u32, u16, u16, PixelType, Vec<usize>)> = Vec::new();
        for &pos in &resolution_positions {
            let ifd_idx = main_ifds[pos];
            let info = Self::ifd_info(&file.ifds[ifd_idx], little_endian)?;
            if ifd_idx != full_ifd_idx && info.pixel_type != full_info.pixel_type {
                continue;
            }
            let key = (
                info.width,
                info.height,
                info.samples_per_pixel,
                info.bits_per_sample,
                info.pixel_type,
            );
            if let Some(level) = levels
                .iter_mut()
                .find(|level| (level.0, level.1, level.2, level.3, level.4) == key)
            {
                level.5.push(ifd_idx);
            } else {
                levels.push((key.0, key.1, key.2, key.3, key.4, vec![ifd_idx]));
            }
        }
        if levels.is_empty() {
            return Ok(());
        }
        // SVSReader `core.reorder()` (CoreMetadataList comparator): stable
        // sort by sizeZ, sizeY, sizeX descending. Aperio stores the strip
        // thumbnail as IFD 1, between the full and reduced resolutions.
        levels.sort_by_key(|level| std::cmp::Reverse((level.5.len(), level.1, level.0)));

        // Drop a "thumbnail" smallest resolution: SVSReader.removeThumbnail()
        // (SVSReader.java:612-630) removes the last pyramid level when it is
        // stored with strips (StripByteCounts present) rather than tiles, per
        // https://github.com/ome/bioformats/issues/3757. Only applies when more
        // than one resolution remains.
        if levels.len() > 1 {
            if let Some(&last_idx) = levels.last().and_then(|level| level.5.first()) {
                let last_ifd = &file.ifds[last_idx];
                let stripped = last_ifd.get(tag::STRIP_BYTE_COUNTS).is_some()
                    && last_ifd.get(tag::TILE_BYTE_COUNTS).is_none();
                if stripped {
                    levels.pop();
                }
            }
        }

        // Build the single pyramid series: level 0 is the main resolution,
        // remaining levels are sub-resolutions.
        let base_ifds = levels[0].5.clone();
        let base_info = Self::ifd_info(&file.ifds[base_ifds[0]], little_endian)?;
        let mut pyramid = Self::single_ifd_series(
            base_ifds[0],
            &file.ifds[base_ifds[0]],
            &base_info,
            little_endian,
        );
        pyramid.ifd_indices = base_ifds;
        pyramid.metadata.size_z = pyramid.ifd_indices.len() as u32;
        pyramid.metadata.size_t = 1;
        pyramid.metadata.image_count = pyramid.ifd_indices.len() as u32;
        let sub_resolutions: Vec<Vec<usize>> =
            levels[1..].iter().map(|level| level.5.clone()).collect();
        pyramid.metadata.resolution_count = 1 + sub_resolutions.len() as u32;
        pyramid.sub_resolutions = sub_resolutions;
        if let Some(desc) = file.ifds[pyramid.ifd_indices[0]].get_str(tag::IMAGE_DESCRIPTION) {
            pyramid.metadata.series_metadata.insert(
                "ImageDescription".into(),
                crate::common::metadata::MetadataValue::String(desc.to_string()),
            );
        }

        let mut new_series = vec![pyramid];

        // Append label/macro as standalone series, label first then macro.
        for &pos in &extra {
            let ifd_idx = main_ifds[pos];
            let info = Self::ifd_info(&file.ifds[ifd_idx], little_endian)?;
            let mut s = Self::single_ifd_series(ifd_idx, &file.ifds[ifd_idx], &info, little_endian);
            let name = if Some(pos) == label_index {
                "label"
            } else {
                "macro"
            };
            s.metadata.series_metadata.insert(
                "svs.image_type".into(),
                crate::common::metadata::MetadataValue::String(name.to_string()),
            );
            new_series.push(s);
        }

        // Java SVSReader reports RGB whole-slide planes as channel-separated
        // (interleaved=false) with dimension order XYCZT (SVSReader.java:516-538).
        for s in &mut new_series {
            s.metadata.dimension_order = crate::common::metadata::DimensionOrder::XYCZT;
            s.metadata.is_interleaved = false;
        }

        self.replace_series(new_series);
        Ok(())
    }

    fn single_ifd_series(
        ifd_index: usize,
        ifd: &Ifd,
        info: &IfdInfo,
        little_endian: bool,
    ) -> TiffSeries {
        let is_rgb = matches!(info.photometric, Photometric::Rgb | Photometric::YCbCr)
            && info.samples_per_pixel >= 3;
        let is_indexed = info.photometric == Photometric::Palette;
        let size_c = if is_rgb || info.photometric == Photometric::Cmyk {
            info.samples_per_pixel as u32
        } else {
            1
        };
        let lookup_table = ifd_palette(ifd);

        let metadata = crate::common::metadata::ImageMetadata {
            size_x: info.width,
            size_y: info.height,
            size_z: 1,
            size_c,
            size_t: 1,
            pixel_type: info.pixel_type,
            bits_per_pixel: (info.bits_per_sample),
            image_count: 1,
            dimension_order: crate::common::metadata::DimensionOrder::XYZTC,
            is_rgb,
            is_interleaved: is_interleaved_rgb(info),
            is_indexed,
            is_little_endian: little_endian,
            resolution_count: 1,
            thumbnail: false,
            false_color: true,
            series_metadata: HashMap::new(),
            lookup_table,
            modulo_z: None,
            modulo_c: None,
            modulo_t: None,
        };

        TiffSeries {
            ifd_indices: vec![ifd_index],
            plane_ifd_indices: Vec::new(),
            metadata,
            sub_resolutions: Vec::new(),
            external_planes: Vec::new(),
            ome_image_index: None,
        }
    }

    /// Resolve the IFD index for a given plane, taking current resolution into account.
    fn resolve_ifd_index(&self, plane_index: u32) -> Result<usize> {
        self.resolve_ifd_index_at(self.current_series, self.current_resolution, plane_index)
    }

    fn resolve_ifd_index_at(
        &self,
        series: usize,
        resolution: usize,
        plane_index: u32,
    ) -> Result<usize> {
        let s = self.series.get(series).ok_or_else(|| {
            BioFormatsError::Format(format!(
                "TIFF reader has no initialized series for current series {}",
                series
            ))
        })?;
        if resolution == 0 {
            // Main resolution
            if !s.plane_ifd_indices.is_empty() {
                return s
                    .plane_ifd_indices
                    .get(plane_index as usize)
                    .and_then(|&idx| idx)
                    .ok_or(BioFormatsError::PlaneOutOfRange(plane_index));
            }
            s.ifd_indices
                .get(plane_index as usize)
                .copied()
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))
        } else {
            // Sub-resolution level (1-based index into sub_resolutions)
            let level = resolution - 1;
            let sub = s.sub_resolutions.get(level).ok_or_else(|| {
                BioFormatsError::Format(format!("resolution level {} out of range", resolution))
            })?;
            sub.get(plane_index as usize)
                .copied()
                .ok_or(BioFormatsError::PlaneOutOfRange(plane_index))
        }
    }

    // OME may map a logical plane to a companion or to a missing local
    // directory. Distinguish such slots from out-of-range plane requests.
    fn ome_slot_without_local_ifd(&self, plane: u32) -> bool {
        self.current_resolution == 0
            && self.series.get(self.current_series).is_some_and(|s| {
                s.ome_image_index.is_some()
                    && matches!(s.plane_ifd_indices.get(plane as usize), Some(None))
            })
    }

    fn external_plane_for(&self, plane_index: u32) -> Option<ExternalPlane> {
        let series = self.series.get(self.current_series)?;
        if self.current_resolution == 0 {
            if let Some(ext) = series
                .external_planes
                .get(plane_index as usize)
                .and_then(Option::as_ref)
            {
                return Some(ext.clone());
            }
        }
        let idx = self.resolve_ifd_index(plane_index).ok()?;
        self.external_sub_ifds.get(&idx).cloned()
    }

    // A companion plane names a physical IFD, not another logical OME plane.
    fn with_tile_companion<T>(
        &self,
        ext: &ExternalPlane,
        plane: u32,
        op: impl FnOnce(&Ifd, &mut TiffStream, bool) -> Result<T>,
    ) -> Result<T> {
        let mut cache = self
            .companion_readers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let file = cache
            .get(&ext.path)?
            .file
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        let index = file.physical_index(ext)?;
        let ifd = file
            .ifds
            .get(index)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane))?;
        op(ifd, &mut file.parser.reader, file.parser.little_endian)
    }

    fn compressed_ifd_index(&self, plane: u32) -> Result<usize> {
        let index = self.resolve_ifd_index(plane)?;
        if self.synthetic_jpeg2000_ifds.contains_key(&index) {
            return Err(BioFormatsError::UnsupportedFormat(
                "Synthetic JPEG 2000 levels have no independent compressed tiles".into(),
            ));
        }
        Ok(index)
    }

    fn with_ndpi_tiles<T>(
        &self,
        plane: u32,
        ifd: &Ifd,
        path: &Path,
        little_endian: bool,
        op: impl FnOnce(&mut CachedNdpiStrip) -> Result<T>,
    ) -> Result<Option<T>> {
        // The restart-marker index reopens the file by path.
        if self.is_mapped()
            || ifd.image_width().unwrap_or(0) <= 2048
            || ifd.image_length().unwrap_or(0) <= 2048
            || !matches!(ifd.compression(), Compression::Jpeg | Compression::JpegNew)
            || ifd.get(65426).is_none()
        {
            return Ok(None);
        }
        let key = (self.current_series, self.current_resolution, plane);
        let mut cache = self.ndpi_strip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(strip) = cache.as_mut().filter(|s| s.key == key) {
            return op(strip).map(Some);
        }
        let info = Self::ifd_info(ifd, little_endian)?;
        if info.strip_offsets.len() != 1
            || info.strip_byte_counts.len() != 1
            || info.rows_per_strip < info.height
        {
            return Ok(None);
        }
        let (Some(markers), Some(&offset), Some(&len)) = (
            info.ndpi_restart_markers,
            info.strip_offsets.first(),
            info.strip_byte_counts.first(),
        ) else {
            return Ok(None);
        };
        let mut file = File::open(path)?;
        let tiles = jpeg_restart::NdpiTiles::new(
            &mut file,
            offset,
            len,
            markers,
            info.jpeg_tables.as_deref(),
            info.width,
            info.height,
        )?;
        op(cache.insert(CachedNdpiStrip { key, file, tiles })).map(Some)
    }

    fn ifd_tile_grid(ifd: &Ifd) -> Result<crate::TileGrid> {
        let w = ifd.image_width().unwrap_or(0);
        let h = ifd.image_length().unwrap_or(0);
        let width = ifd.tile_width().unwrap_or(w);
        let height = ifd
            .tile_length()
            .unwrap_or_else(|| ifd.get_u32(tag::ROWS_PER_STRIP).unwrap_or(h).min(h));
        if width == 0 || height == 0 {
            return Err(BioFormatsError::Format("Zero TIFF tile dimension".into()));
        }
        Ok(crate::TileGrid {
            last_size: None,
            columns: w.div_ceil(width),
            rows: h.div_ceil(height),
            first: crate::TileBounds {
                x: 0,
                y: 0,
                width,
                height,
            },
            codec: crate::TileCodec::Tiff(ifd.compression()),
        })
    }

    fn read_stored_tile(
        ifd: &Ifd,
        reader: &mut TiffStream,
        little_endian: bool,
        col: u32,
        row: u32,
    ) -> Result<Option<Vec<u8>>> {
        let grid = Self::ifd_tile_grid(ifd)?;
        grid.bounding_box(col, row)?;
        let index = usize::try_from(u64::from(row) * u64::from(grid.columns) + u64::from(col))
            .map_err(|_| BioFormatsError::Format("TIFF tile index overflow".into()))?;
        let (offsets, counts) = if ifd.is_tiled() {
            (tag::TILE_OFFSETS, tag::TILE_BYTE_COUNTS)
        } else {
            (tag::STRIP_OFFSETS, tag::STRIP_BYTE_COUNTS)
        };
        let get = |key| match ifd.get(key)? {
            IfdValue::Long(v) | IfdValue::IFD(v) => v.get(index).copied().map(u64::from),
            IfdValue::Long8(v) | IfdValue::IFD8(v) => v.get(index).copied(),
            IfdValue::Short(v) => v.get(index).copied().map(u64::from),
            IfdValue::Byte(v) => v.get(index).copied().map(u64::from),
            other => other.as_vec_u64().get(index).copied(),
        };
        let Some(offset) = get(offsets).or_else(|| get(tag::STRIP_OFFSETS)) else {
            return Ok(None);
        };
        let length = match get(counts).or_else(|| get(tag::STRIP_BYTE_COUNTS)) {
            Some(n) => n,
            None if ifd.get(counts).is_none() => {
                let info = Self::ifd_info(ifd, little_endian)?;
                let (_, length, ..) = tiff_compressed_block(&info, col.into(), row.into())?;
                length
            }
            None => return Ok(None),
        };
        if length == 0 || offset == 0 {
            return Ok(None);
        }
        // LZW decoders may estimate extra input for incomplete strips,
        // but the stored byte count is the boundary for raw tile access.
        let tables = match ifd.get(tag::JPEG_TABLES) {
            Some(IfdValue::Undefined(t) | IfdValue::Byte(t))
                if matches!(ifd.compression(), Compression::Jpeg | Compression::JpegNew) =>
            {
                Some(t)
            }
            _ => None,
        };
        if length > i32::MAX as u64 || offset.saturating_add(length) > reader.length()? {
            return Err(BioFormatsError::Format(
                "TIFF tile extends beyond file".into(),
            ));
        }
        let mut bytes = crate::common::io::read_bytes_at(reader, offset, length as usize)?;
        // Read exactly the stored length, then drop duplicate JPEG markers.
        // Skipping SOI before a full-length read would consume adjacent data.
        if let Some(tables) = tables {
            bytes = merge_jpeg_tables(tables, &bytes);
        }
        Ok(Some(bytes))
    }

    fn compressed_info_for_ifd(
        &self,
        ifd_index: usize,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        if self.synthetic_jpeg2000_ifds.contains_key(&ifd_index) {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "Synthetic JPEG 2000 levels have no independent compressed tiles".into(),
            });
        }
        if self.is_mapped() {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "in-memory TIFF has no file byte ranges".into(),
            });
        }
        let info = self.physical_layout(ifd_index)?;
        let Some(codec) = tiff_lossy_codec(&info) else {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: format!(
                    "TIFF compression {:?} is not a supported lossy block codec",
                    info.compression
                ),
            });
        };
        let (tile_width, tile_height, tiles_across, tiles_down) = tiff_compressed_grid(&info)?;
        let modes = tiff_compressed_modes(&info);
        if modes.is_empty() {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "TIFF compressed block mode is not supported".into(),
            });
        }
        Ok(CompressedExtractionSupport::Supported(
            CompressedLevelInfo {
                plane_index,
                level,
                width: u64::from(info.width),
                height: u64::from(info.height),
                tile_width,
                tile_height,
                tiles_across,
                tiles_down,
                codec,
                modes,
                constraints: vec![
                    CompressedExtractionConstraint::RequiresCustomZarrCodec,
                    CompressedExtractionConstraint::EdgeTilesMayBePartial,
                ],
            },
        ))
    }

    fn compressed_tile_for_ifd(
        &mut self,
        ifd_index: usize,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        if self.synthetic_jpeg2000_ifds.contains_key(&ifd_index) {
            return Err(BioFormatsError::UnsupportedFormat(
                "Synthetic JPEG 2000 levels have no independent compressed tiles".into(),
            ));
        }
        if self.is_mapped() {
            return Err(BioFormatsError::UnsupportedFormat(
                "in-memory TIFF has no file byte ranges".into(),
            ));
        }
        let path = self.path.clone().ok_or(BioFormatsError::NotInitialized)?;
        let info = self.physical_layout(ifd_index)?;
        let codec = tiff_lossy_codec(&info).ok_or_else(|| {
            BioFormatsError::UnsupportedFormat(format!(
                "TIFF compression {:?} is not a supported lossy block codec",
                info.compression
            ))
        })?;
        let (
            offset,
            length,
            origin_x,
            origin_y,
            width,
            height,
            nominal_tile_width,
            nominal_tile_height,
        ) = tiff_compressed_block(&info, col, row)?;
        let modes = tiff_compressed_modes(&info);
        let mode = if modes.contains(&CompressedTileMode::OriginalBytes)
            && mode_allowed(preferred_modes, CompressedTileMode::OriginalBytes)
        {
            CompressedTileMode::OriginalBytes
        } else if modes.contains(&CompressedTileMode::DerivedLosslessJpeg)
            && mode_allowed(preferred_modes, CompressedTileMode::DerivedLosslessJpeg)
        {
            CompressedTileMode::DerivedLosslessJpeg
        } else {
            return Err(BioFormatsError::UnsupportedFormat(
                "requested compressed tile modes are not available for this TIFF block".into(),
            ));
        };
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let stream = &mut file.parser.reader;
        if offset == 0 || length == 0 {
            // Sparse blocks decode as blank pixels but have no source
            // codestream. In particular JPEGTables alone is not a tile.
            return Err(BioFormatsError::UnsupportedFormat(
                "TIFF block has no stored compressed bytes".into(),
            ));
        }
        let plain = matches!(stream, TiffStream::File(r) if !r.get_ref().is_compressed());
        let bytes = if mode == CompressedTileMode::OriginalBytes && plain {
            let file_len = match file.range_file_len {
                Some(len) => len,
                None => *file.range_file_len.insert(stream.length()?),
            };
            if offset.checked_add(length).is_none_or(|end| end > file_len) {
                return Err(BioFormatsError::Io(
                    std::io::ErrorKind::UnexpectedEof.into(),
                ));
            }
            CompressedBytes::FileRange {
                path,
                offset,
                length,
            }
        } else {
            // Reuse the parser's decoder for consecutive strips. Reopening
            // gzip/bzip2 here would inflate every preceding strip again.
            stream.seek(SeekFrom::Start(offset))?;
            let mut data = Vec::new();
            if stream.by_ref().take(length).read_to_end(&mut data)? as u64 != length {
                return Err(BioFormatsError::Io(
                    std::io::ErrorKind::UnexpectedEof.into(),
                ));
            }
            if mode == CompressedTileMode::DerivedLosslessJpeg {
                let tables = info.jpeg_tables.as_deref().ok_or_else(|| {
                    BioFormatsError::UnsupportedFormat(
                        "TIFF derived standalone JPEG requires JPEGTables".into(),
                    )
                })?;
                data = merge_jpeg_tables(tables, &data);
            }
            CompressedBytes::Owned(data)
        };
        Ok(CompressedTile {
            plane_index,
            level,
            col,
            row,
            origin_x,
            origin_y,
            width,
            height,
            nominal_tile_width,
            nominal_tile_height,
            codec,
            mode,
            bytes,
        })
    }

    /// Read one plane region from a companion TIFF, opening (and caching) a
    /// `TiffReader` for that file. Mirrors Java OMETiffReader delegating to the
    /// per-plane `reader` for files other than the current one. The companion is
    /// a plain (non-OME) TIFF whose IFDs map sequentially onto series planes.
    fn read_external_plane(
        &mut self,
        plane: &ExternalPlane,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let output_le = self.metadata().is_little_endian;
        let reader = self
            .companion_readers
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .get(&plane.path)?;

        // The OME-XML `<TiffData IFD=N>` references a PHYSICAL IFD in the
        // companion file, not a logical plane. Read that IFD directly. Going
        // through the companion's own series/logical-plane mapping is wrong when
        // the companion is itself a multi-file OME-TIFF: e.g. for the tubhiswt
        // pair, C1's own OME-XML maps its logical plane 0 back to C0 (external),
        // so `open_bytes(0)` on C1 would return C0's pixels. The physical IFD 0
        // of C1 is the C1 data we want. (Java's OMETiffReader likewise indexes
        // the companion by IFD.)
        let file = reader
            .file
            .as_mut()
            .ok_or(BioFormatsError::NotInitialized)?;
        let idx = file.physical_index(plane)?;
        let le = file.parser.little_endian;
        let sample_bytes = if le == output_le {
            1
        } else {
            reader.physical_layout(idx)?.pixel_type.bytes_per_sample()
        };
        let mut bytes = reader.read_physical_ifd_region(idx, x, y, w, h)?;
        if sample_bytes > 1 {
            for sample in bytes.chunks_exact_mut(sample_bytes) {
                sample.reverse();
            }
        }
        Ok(bytes)
    }

    /// Read a region from a PHYSICAL IFD index, bypassing all series / logical-
    /// plane / OME companion mapping. `(x, y, w, h)` clamp to the IFD's bounds;
    /// passing the full IFD size reads the whole plane. Used for companion-file
    /// reads where the OME-XML references a raw IFD number.
    pub fn read_physical_ifd_region(
        &mut self,
        ifd_index: usize,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        self.get_samples(ifd_index, x, y, w, h)
    }

    fn blank_plane_region(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let meta = self.metadata();
        crate::common::region::validate_region("TIFF", meta.size_x, meta.size_y, x, y, w, h)?;
        let samples = crate::common::ome_metadata::rgb_channel_count(meta);
        let len = checked_mul_usize(w as usize, h as usize, "OME blank plane pixels")
            .and_then(|v| checked_mul_usize(v, samples as usize, "OME blank plane samples"))
            .and_then(|v| {
                checked_mul_usize(
                    v,
                    meta.pixel_type.bytes_per_sample(),
                    "OME blank plane bytes",
                )
            })?;
        let mut out = checked_vec_with_capacity(len, "OME blank plane")?;
        out.resize(len, 0);
        Ok(out)
    }

    /// Read raw bytes for one plane from the file.
    fn get_samples(&mut self, ifd_index: usize, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
        let mut info = self.physical_layout(ifd_index)?;
        let little_endian = self.is_little_endian();
        if info.compression == Compression::Nikon {
            let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
            let info = Arc::make_mut(&mut info);
            info.nikon_compression_options = super::nikon::extract_compression_options(
                &mut file.parser,
                &file.ifds,
                info.bits_per_sample,
            )?;
        }
        validate_region(&info, x, y, w, h)?;

        let mut data = if info.is_tiled {
            self.get_tiled_samples(&info, x, y, w, h, 0)?
        } else {
            self.get_stripped_samples(&info, x, y, w, h, 0)?
        };
        // Predictors and cropping operate on stored samples. Widen only once,
        // after assembling the requested region in its final channel order.
        let bits = if info.sample_format == 2 {
            info.sample_precision()
        } else {
            info.decoded_bits()
        };
        match (bits, info.sample_format) {
            (16, 3) | (17..=24, _) => widen_samples(data, &info, little_endian),
            (bits, 2) if bits > 1 && bits % 8 != 0 => {
                // Packed signed samples use two's complement at the declared
                // depth. Fill the unused high bits only after inversion.
                let bytes = usize::from(bits.div_ceil(8));
                let high = if little_endian { bytes - 1 } else { 0 };
                let sign = 1u8 << (bits % 8 - 1);
                for sample in data.chunks_exact_mut(bytes) {
                    if sample[high] & sign != 0 {
                        sample[high] |= !(sign - 1);
                    }
                }
                Ok(data)
            }
            _ => Ok(data),
        }
    }

    fn get_stripped_samples(
        &mut self,
        info: &IfdInfo,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        _plane_byte_len: usize,
    ) -> Result<Vec<u8>> {
        if info.planar_config == 2 && info.samples_per_pixel > 1 {
            return self.get_planar_stripped_samples(info, x, y, w, h);
        }
        let planarize_rgb = should_planarize_chunky_rgb(info, self.path.as_deref());

        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        // JPEG/JPEG-XR-compressed YCbCr decodes to RGB inside the codec, so it
        // takes the generic chunky path below (ycbcr = false). Only the manual
        // TIFF YCbCr conversion path has the 8-bit/chunky restriction.
        let jpeg_ycbcr = ycbcr_decoded_by_jpeg(info);
        if info.photometric == Photometric::YCbCr && !jpeg_ycbcr && is_unsupported_ycbcr(info) {
            return Err(BioFormatsError::UnsupportedFormat(
                "Only 8-bit chunky non-JPEG TIFF YCbCr is supported".into(),
            ));
        }

        let bytes_per_sample = (info.decoded_bits() as u32 + 7) / 8;
        let effective_spp = info.samples_per_pixel as u32;
        let packed_row_layout = info.decoded_bits() % 8 != 0;
        let subbyte_samples = info.decoded_bits() < 8;
        let ycbcr = info.photometric == Photometric::YCbCr && !jpeg_ycbcr;
        let row_bytes = if ycbcr {
            checked_ycbcr_strip_bytes(info.width, 1, info.ycbcr_subsampling)?
        } else if packed_row_layout {
            checked_packed_row_bytes(info.width, effective_spp, info.decoded_bits())?
        } else {
            checked_row_bytes(info.width, effective_spp, bytes_per_sample)?
        };

        let rows_per_strip = if info.rows_per_strip == 0 || info.rows_per_strip >= info.height {
            info.height
        } else {
            info.rows_per_strip
        };

        // Java IFD.getStripByteCounts (IFD.java:870-877) doubles the stored LZW
        // strip byte counts when RowsPerStrip is absent OR imageLength is not an
        // exact multiple of RowsPerStrip[0] (the clamped value). The doubled count
        // is the number of compressed bytes read per strip; decompression still
        // stops at `expected` output bytes. Gated strictly on LZW so the common
        // path is untouched.
        let lzw_double_byte_counts = info.compression == Compression::Lzw
            && (!info.rows_per_strip_present
                || rows_per_strip == 0
                || info.height % rows_per_strip != 0);

        let file_len = file
            .parser
            .reader
            .seek(SeekFrom::End(0))
            .map_err(BioFormatsError::Io)?;
        let contiguous_end = info.contiguous_strip_end.filter(|&end| end <= file_len);

        if (effective_spp == 1 || info.planar_config == 1)
            && info.decoded_bits() % 8 == 0
            && info.photometric != Photometric::MinIsWhite
            && info.photometric != Photometric::Cmyk
            && info.photometric != Photometric::YCbCr
            && info.compression == Compression::None
            && info.fill_order != 2
            && !info.strip_offsets.is_empty()
            && !info.strip_byte_counts.is_empty()
            && info.strip_offsets[0]
                .checked_add(info.strip_byte_counts[0])
                .is_some_and(|end| end <= file_len)
            && (info.strip_offsets.len() == 1 || contiguous_end.is_some())
        {
            // This branch has a single physical strip or an equivalent
            // contiguous run. Batch dense rows and never consume unrelated
            // bytes after a short final strip.
            let offset = info.strip_offsets[0];
            let mut count = contiguous_end.map_or(info.strip_byte_counts[0], |end| end - offset);
            // Some writers report the number of pixels instead of bytes.
            if count == u64::from(info.width) * u64::from(info.height) && bytes_per_sample > 1 {
                count = count
                    .saturating_mul(u64::from(bytes_per_sample))
                    .min(file_len - offset);
            }
            let stride = row_bytes as u64;
            let row_len = checked_row_bytes(w, effective_spp, bytes_per_sample)?;
            let out_len = checked_mul_usize(h as usize, row_len, "TIFF direct output")?;
            let mut out = checked_vec_with_capacity(out_len, "TIFF direct output")?;
            out.resize(out_len, 0);
            let first = stride
                .checked_mul(u64::from(y))
                .and_then(|n| {
                    n.checked_add(
                        u64::from(x) * u64::from(effective_spp) * u64::from(bytes_per_sample),
                    )
                })
                .ok_or_else(|| {
                    BioFormatsError::Format("TIFF direct crop offset overflows".into())
                })?;
            let available = count.saturating_sub(first);
            if available > 0 {
                let whole = (available / stride + u64::from(available % stride >= row_len as u64))
                    .min(u64::from(h)) as usize;
                let tail = if whole < h as usize && available % stride < row_len as u64 {
                    (available % stride) as usize
                } else {
                    0
                };
                // The seek to EOF above emptied the parser's BufReader. Keep
                // it empty throughout this branch, including the final partial
                // row. Otherwise each sparse seek discards an entire buffer.
                debug_assert!(file.parser.reader.buffer().is_empty());
                let mut raw = file.parser.reader.get_mut();
                let (rows, rest) = out.split_at_mut(whole * row_len);
                if !rows.is_empty() {
                    crate::common::io::read_raw_rows(
                        &mut raw,
                        offset + first,
                        stride,
                        row_len,
                        rows,
                    )?;
                }
                if tail != 0 {
                    raw.seek(SeekFrom::Start(offset + first + whole as u64 * stride))?;
                    raw.read_exact(&mut rest[..tail])?;
                }
            }

            if effective_spp > 1 {
                out = split_channels(
                    &out,
                    w,
                    h,
                    effective_spp,
                    bytes_per_sample,
                    "TIFF direct RGB output",
                )?;
            }
            return Ok(out);
        }

        // A restart window can return a narrow crop directly. Defer the
        // full-width row allocation until we know it is actually needed.
        let allocate_rows = |stride: usize| -> Result<Vec<u8>> {
            let len = checked_mul_usize(h as usize, stride, "TIFF crop row bytes")?;
            checked_vec_with_capacity(len, "TIFF crop rows")
        };
        let mut plane_rows = Vec::new();
        // For subsampled YCbCr, RGB is accumulated per-plane (R then G then B) as
        // strips are decoded, so partial-row reads (a strip overlapping only part of
        // the requested y range) work like Java's per-block unpacking.
        let mut ycbcr_r: Vec<u8> = Vec::new();
        let mut ycbcr_g: Vec<u8> = Vec::new();
        let mut ycbcr_b: Vec<u8> = Vec::new();
        let y_end = y
            .checked_add(h)
            .ok_or_else(|| BioFormatsError::Format("TIFF region y range overflows".into()))?;

        // Windowed single-strip JPEG fast path (NDPI / whole-slide). When a level
        // is stored as ONE baseline JPEG strip covering the whole image, decode
        // only the band of MCU rows overlapping [y, y_end) via restart markers
        // instead of materialising the entire plane. Falls back to the generic
        // strip loop below when the JPEG lacks restart markers / is unaligned.
        let mut used_window = false;

        // NDPI marker-driven windowing: a Hamamatsu level is one JPEG strip that
        // can exceed 4 GB (full resolution). Its restart-marker offsets live in a
        // dedicated TIFF tag, so we can window WITHOUT reading the whole strip —
        // only the JPEG header and the requested band's intervals are read from
        // disk. This is the only path that keeps the >4 GB level bounded.
        // Predictors depend on earlier samples in the row. Preserve the
        // normal strip predictor pass for those files.
        if matches!(info.compression, Compression::Jpeg | Compression::JpegNew)
            && info.predictor == 1
            && !ycbcr
            && info.strip_offsets.len() == 1
            && info.strip_byte_counts.len() == 1
            && info.rows_per_strip >= info.height
        {
            let offset = info.strip_offsets[0];
            let length = info.strip_byte_counts[0];
            let decoded = info
                .ndpi_restart_markers
                .as_deref()
                .and_then(|markers| {
                    jpeg_restart::decode_rows_ndpi(
                        &mut file.parser.reader,
                        offset,
                        length,
                        markers,
                        info.jpeg_tables.as_deref(),
                        info.width,
                        info.height,
                        x,
                        y,
                        w,
                        h,
                        jpeg_color_for(info),
                    )
                })
                .or_else(|| {
                    // TIFFs without an NDPI marker table still have a restart
                    // structure in the JPEG itself. Scan it once, bounded by the
                    // strip length, then read the requested intervals directly.
                    let index = info
                        .jpeg_index
                        .get_or_init(|| {
                            if length > 2 << 30 || offset >= file_len {
                                return None;
                            }
                            jpeg_restart::index_strip(
                                &mut file.parser.reader,
                                offset,
                                length.min(file_len - offset),
                                info.jpeg_tables.as_deref(),
                            )
                            .filter(|index| index.dimensions() == (info.width, info.height))
                            .map(Arc::new)
                        })
                        .as_ref()?;
                    index.decode_region_from(
                        &mut file.parser.reader,
                        offset,
                        x,
                        y,
                        w,
                        h,
                        jpeg_color_for(info),
                    )
                });
            if let Some(result) = decoded {
                let band = result?;
                let pixel_bytes = band
                    .pixels
                    .len()
                    .checked_div(band.band_width as usize * band.band_height.max(1) as usize)
                    .filter(|&c| c > 0)
                    .unwrap_or(effective_spp as usize);
                if matches!(info.decoded_bits(), 8 | 16)
                    && pixel_bytes % bytes_per_sample as usize == 0
                    && !packed_row_layout
                    && !subbyte_samples
                    && x >= band.band_x0
                    && x.checked_add(w)
                        .is_some_and(|end| end <= band.band_x0 + band.band_width)
                    && y >= band.band_y0
                    && y_end <= band.band_y0 + band.band_height
                {
                    let src_x = (x - band.band_x0) as usize;
                    let src_y = (y - band.band_y0) as usize;
                    let band_stride = band.band_width as usize * pixel_bytes;
                    let row_len = w as usize * pixel_bytes;
                    let mut out =
                        checked_vec_with_capacity(h as usize * row_len, "TIFF JPEG cropped band")?;
                    for row in 0..h as usize {
                        let src = (src_y + row) * band_stride + src_x * pixel_bytes;
                        let end = src.checked_add(row_len).ok_or_else(|| {
                            BioFormatsError::Format("TIFF JPEG cropped band row overflows".into())
                        })?;
                        out.extend_from_slice(band.pixels.get(src..end).ok_or_else(|| {
                            BioFormatsError::InvalidData(
                                "TIFF JPEG cropped band row is outside decoded data".into(),
                            )
                        })?);
                    }
                    super::compression::jpeg_sample_order(
                        &mut out,
                        info.bits_per_sample,
                        file.parser.little_endian,
                    );
                    apply_photometric(&mut out, info, file.parser.little_endian);
                    return finish_get_samples(
                        out,
                        w,
                        h,
                        pixel_bytes as u32 / bytes_per_sample,
                        bytes_per_sample,
                        planarize_rgb,
                        "TIFF JPEG cropped band",
                    );
                }
                // The band is a sub-rectangle [band_x0, band_x0+band_width) ×
                // [band_y0, band_y0+band_height) that fully contains the
                // requested [x,x+w) columns. Emit `h` FULL-WIDTH rows (with the
                // band's columns placed at `band_x0`, the rest left zero) so the
                // shared apply_photometric + column-crop below produce exactly
                // the same output as the generic path. Only the [x,x+w) columns
                // — which lie inside the band — survive the crop.
                let band_stride = band.band_width as usize * pixel_bytes;
                plane_rows = allocate_rows(row_bytes)?;
                let dst_off = band.band_x0 as usize * pixel_bytes;
                let copy_len = band_stride.min(row_bytes.saturating_sub(dst_off));
                for out_row in 0..h as usize {
                    let img_row = y as usize + out_row;
                    let band_row = img_row.saturating_sub(band.band_y0 as usize);
                    let mut full = vec![0u8; row_bytes];
                    let rs = checked_mul_usize(band_row, band_stride, "TIFF JPEG band row")?;
                    if let Some(src) = band.pixels.get(rs..rs + copy_len) {
                        full[dst_off..dst_off + copy_len].copy_from_slice(src);
                    }
                    plane_rows.extend_from_slice(&full);
                }
                used_window = true;
            }
        }

        // Memory safety valve: a single strip covering the whole plane that we
        // could NOT window (no JPEG restart markers, unaligned intervals, or a
        // garbage >4 GB-NDPI strip) would otherwise be decoded in full here,
        // materialising the entire gigapixel plane (observed: 144 GiB on the
        // 6.5 GB Hamamatsu slide). Refuse it instead of OOMing. Real small
        // single-strip planes (< cap) and multi-strip/tiled reads are unaffected.
        // JPEG 2000 strips decode only the requested window (see
        // decompress_with_jpeg2000_reduce), so plane_rows holds w-wide rows.
        let jpeg2000_window =
            info.compression == Compression::Jpeg2000 && !ycbcr && !packed_row_layout;
        if !used_window
            && !jpeg2000_window
            && info.strip_offsets.len() == 1
            && info.rows_per_strip >= info.height
        {
            let bps = ((info.decoded_bits() as u64) + 7) / 8;
            let plane_bytes = (info.width as u64)
                .saturating_mul(info.height as u64)
                .saturating_mul(info.samples_per_pixel as u64)
                .saturating_mul(bps);
            const HARD_CAP: u64 = 1 << 30; // 1 GiB
            if plane_bytes > HARD_CAP {
                return Err(BioFormatsError::UnsupportedFormat(format!(
                    "single-strip plane is ~{} MiB and could not be windowed (no JPEG restart markers / unaligned intervals); refusing full-plane decode to avoid exhausting memory",
                    plane_bytes >> 20
                )));
            }
        }

        if !used_window {
            plane_rows = allocate_rows(if jpeg2000_window {
                checked_row_bytes(w, effective_spp, bytes_per_sample)?
            } else {
                row_bytes
            })?;
        }
        let strips = strip_window(y, y_end, rows_per_strip, info.strip_offsets.len());
        for strip_idx in strips.take_while(|_| !used_window) {
            let strip_start_row = checked_strip_start_row(strip_idx, rows_per_strip)?;
            let strip_end_row = strip_start_row
                .checked_add(rows_per_strip)
                .unwrap_or(u32::MAX)
                .min(info.height);

            let offset = info.strip_offsets[strip_idx];
            let mut byte_count = info.strip_byte_counts[strip_idx] as usize;
            if lzw_double_byte_counts {
                // Read up to double the stored count (Java IFD.java:870-877), but
                // never past the end of the file. The LZW decoder stops at the EOI
                // marker, so trailing bytes from the next strip / file tail are
                // harmless; this only guards the read length so read_exact (which
                // requires exactly N bytes) does not fail near EOF.
                let doubled = byte_count.saturating_mul(2);
                let remaining = file
                    .parser
                    .reader
                    .seek(SeekFrom::End(0))
                    .ok()
                    .map(|end| end.saturating_sub(offset) as usize)
                    .unwrap_or(doubled);
                byte_count = doubled.min(remaining);
            }

            let strip_rows = strip_end_row - strip_start_row;
            let expected = if ycbcr {
                checked_ycbcr_strip_bytes(info.width, strip_rows, info.ycbcr_subsampling)?
            } else {
                checked_mul_usize(strip_rows as usize, row_bytes, "TIFF strip byte count")?
            };

            // Crop rows within this strip to the requested y range
            let row_start = y.saturating_sub(strip_start_row) as usize;
            let row_end = y_end.saturating_sub(strip_start_row).min(strip_rows) as usize;
            let window =
                jpeg2000_window.then_some((x, row_start as u32, w, (row_end - row_start) as u32));

            if matches!(info.compression, Compression::Jpeg | Compression::JpegNew) {
                // A stale NDPI strip count can cover gigabytes beyond EOF.
                // Padding compressed bytes to that count cannot restore JPEG data.
                byte_count = byte_count.min(file_len.saturating_sub(offset) as usize);
                if byte_count > 2 << 30 {
                    return Err(BioFormatsError::UnsupportedFormat(
                        "JPEG strip is too large to decode without restart windows".into(),
                    ));
                }
            }
            let mut block = get_tile_bytes_or_zero(&mut file.parser.reader, offset, byte_count)?;
            if let Some(bytes) = &mut block {
                apply_fill_order(bytes, info.fill_order, info.compression);
            }
            let tables = info.jpeg_tables.as_deref();
            let strip_data = if let Some(compressed) = block {
                let mut decoded = decompress_with_jpeg2000_reduce(
                    &compressed,
                    info.compression,
                    expected,
                    info.predictor,
                    effective_spp as u16,
                    info.decoded_bits(),
                    info.width,
                    strip_rows,
                    file.parser.little_endian,
                    tables,
                    info.nikon_compression_options.as_ref(),
                    jpeg_color_for(info),
                    info.jpeg2000_reduce,
                    info.t4_options,
                    window,
                )?;
                if window.is_some() {
                    plane_rows.extend_from_slice(&decoded);
                    continue;
                }
                if info.compression != Compression::Nikon {
                    normalize_decompressed_block(&mut decoded, expected);
                } else {
                    decoded.truncate(expected);
                }
                decoded
            } else if window.is_some() {
                let len = checked_row_bytes(w, effective_spp, bytes_per_sample)?
                    .checked_mul(row_end - row_start)
                    .ok_or_else(|| BioFormatsError::Format("TIFF strip window overflows".into()))?;
                plane_rows.resize(plane_rows.len() + len, 0);
                continue;
            } else {
                vec![0; expected]
            };

            if ycbcr {
                // Decode this strip's subsampled YCbCr to planar RGB covering the
                // strip's full height, then keep only the requested rows. This
                // supports partial-row reads of strips spanning subsampling blocks.
                let rgb = decode_ycbcr_chunky(
                    &strip_data,
                    info.width,
                    strip_rows,
                    info.ycbcr_subsampling,
                    info.ycbcr_coefficients,
                    info.ycbcr_reference_black_white,
                )?;
                let plane_len = checked_mul_usize(
                    info.width as usize,
                    strip_rows as usize,
                    "TIFF YCbCr plane length",
                )?;
                let row_w = info.width as usize;
                let two_plane_len = checked_mul_usize(2, plane_len, "TIFF YCbCr plane length")?;
                let three_plane_len = checked_mul_usize(3, plane_len, "TIFF YCbCr plane length")?;
                let r_plane = rgb.get(0..plane_len).ok_or_else(|| {
                    BioFormatsError::Format("TIFF YCbCr decoded R plane is truncated".into())
                })?;
                let g_plane = rgb.get(plane_len..two_plane_len).ok_or_else(|| {
                    BioFormatsError::Format("TIFF YCbCr decoded G plane is truncated".into())
                })?;
                let b_plane = rgb.get(two_plane_len..three_plane_len).ok_or_else(|| {
                    BioFormatsError::Format("TIFF YCbCr decoded B plane is truncated".into())
                })?;
                let rows_start = checked_mul_usize(row_start, row_w, "TIFF YCbCr crop offset")?;
                let rows_end = checked_mul_usize(row_end, row_w, "TIFF YCbCr crop offset")?;
                ycbcr_r.extend_from_slice(r_plane.get(rows_start..rows_end).ok_or_else(|| {
                    BioFormatsError::Format(
                        "TIFF YCbCr R crop range is outside decoded data".into(),
                    )
                })?);
                ycbcr_g.extend_from_slice(g_plane.get(rows_start..rows_end).ok_or_else(|| {
                    BioFormatsError::Format(
                        "TIFF YCbCr G crop range is outside decoded data".into(),
                    )
                })?);
                ycbcr_b.extend_from_slice(b_plane.get(rows_start..rows_end).ok_or_else(|| {
                    BioFormatsError::Format(
                        "TIFF YCbCr B crop range is outside decoded data".into(),
                    )
                })?);
                continue;
            }

            for row in row_start..row_end {
                let rs = checked_mul_usize(row, row_bytes, "TIFF strip row offset")?;
                let re = rs.checked_add(row_bytes).ok_or_else(|| {
                    BioFormatsError::Format("TIFF strip row range overflows".into())
                })?;
                if let Some(row_data) = strip_data.get(rs..re) {
                    plane_rows.extend_from_slice(row_data);
                } else if info.compression != Compression::Nikon {
                    return Err(BioFormatsError::InvalidData(format!(
                        "TIFF strip {strip_idx} row {row} is outside decoded data"
                    )));
                }
            }
        }

        if ycbcr {
            if x == 0 && w == info.width {
                let ycbcr_len = ycbcr_r
                    .len()
                    .checked_add(ycbcr_g.len())
                    .and_then(|v| v.checked_add(ycbcr_b.len()))
                    .ok_or_else(|| {
                        BioFormatsError::Format("TIFF YCbCr output length overflows".into())
                    })?;
                let mut out = checked_vec_with_capacity(ycbcr_len, "TIFF YCbCr output")?;
                out.extend_from_slice(&ycbcr_r);
                out.extend_from_slice(&ycbcr_g);
                out.extend_from_slice(&ycbcr_b);
                return Ok(out);
            }
            // Crop each plane (single sample per pixel) and emit planar R, G, B.
            let r = crop_unpacked_rows(&ycbcr_r, info.width, 1, x, w, h);
            let g = crop_unpacked_rows(&ycbcr_g, info.width, 1, x, w, h);
            let b = crop_unpacked_rows(&ycbcr_b, info.width, 1, x, w, h);
            let ycbcr_len = r
                .len()
                .checked_add(g.len())
                .and_then(|v| v.checked_add(b.len()))
                .ok_or_else(|| {
                    BioFormatsError::Format("TIFF YCbCr output length overflows".into())
                })?;
            let mut out = checked_vec_with_capacity(ycbcr_len, "TIFF YCbCr output")?;
            out.extend_from_slice(&r);
            out.extend_from_slice(&g);
            out.extend_from_slice(&b);
            return Ok(out);
        }

        if packed_row_layout {
            let mut out = unpack_bytes_packed(
                &plane_rows,
                info.width,
                h,
                effective_spp,
                info.decoded_bits(),
                file.parser.little_endian,
                x..x + w,
            )?;
            apply_photometric(&mut out, info, file.parser.little_endian);
            if planarize_rgb {
                out = split_channels(
                    &out,
                    w,
                    h,
                    effective_spp,
                    bytes_per_sample,
                    "TIFF RGB output",
                )?;
            }
            return Ok(out);
        }

        apply_photometric(&mut plane_rows, info, file.parser.little_endian);

        if jpeg2000_window
            && !(x == 0 && w == info.width)
            && plane_rows.len()
                != h as usize * checked_row_bytes(w, effective_spp, bytes_per_sample)?
        {
            return Err(BioFormatsError::InvalidData(
                "TIFF decoded plane window is missing rows".into(),
            ));
        }
        let mut out = if (x == 0 && w == info.width) || jpeg2000_window {
            plane_rows
        } else {
            let x_start = checked_row_bytes(x, effective_spp, bytes_per_sample)?;
            let x_len = checked_row_bytes(w, effective_spp, bytes_per_sample)?;
            let full_row = row_bytes;
            let out_len = checked_mul_usize(h as usize, x_len, "TIFF cropped output length")?;
            let mut out = checked_vec_with_capacity(out_len, "TIFF cropped output")?;
            for row in 0..h as usize {
                let row_start = checked_mul_usize(row, full_row, "TIFF plane row offset")?;
                let row_end = row_start.checked_add(full_row).ok_or_else(|| {
                    BioFormatsError::Format("TIFF plane row range overflows".into())
                })?;
                let src = plane_rows.get(row_start..row_end).ok_or_else(|| {
                    BioFormatsError::InvalidData(format!("TIFF decoded plane row {row} is missing"))
                })?;
                let x_end = x_start
                    .checked_add(x_len)
                    .ok_or_else(|| BioFormatsError::Format("TIFF crop x range overflows".into()))?;
                out.extend_from_slice(src.get(x_start..x_end).ok_or_else(|| {
                    BioFormatsError::Format("TIFF crop range is outside decoded row".into())
                })?);
            }
            out
        };
        if planarize_rgb {
            out = split_channels(
                &out,
                w,
                h,
                effective_spp,
                bytes_per_sample,
                "TIFF RGB output",
            )?;
        }
        Ok(out)
    }

    fn get_planar_stripped_samples(
        &mut self,
        info: &IfdInfo,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let bytes_per_sample = (info.decoded_bits() as u32 + 7) / 8;
        let packed_samples = info.decoded_bits() % 8 != 0;
        // For sub-byte planar samples, each channel's row is stored as packed bits
        // (one sample per pixel) padded to a byte boundary, matching Java's per-row
        // skipBits handling in TiffParser.unpackBytes.
        let channel_row_bytes = if packed_samples {
            checked_packed_row_bytes(info.width, 1, info.decoded_bits())?
        } else {
            checked_row_bytes(info.width, 1, bytes_per_sample)?
        };
        let rows_per_strip = if info.rows_per_strip == 0 || info.rows_per_strip >= info.height {
            info.height
        } else {
            info.rows_per_strip
        };
        let strips_per_channel = div_ceil_u32(info.height, rows_per_strip);
        // Mirror the LZW StripByteCount doubling in the chunky path / Java
        // IFD.getStripByteCounts (IFD.java:870-877): gated strictly on LZW with
        // RowsPerStrip absent or not evenly dividing the image height.
        let lzw_double_byte_counts = info.compression == Compression::Lzw
            && (!info.rows_per_strip_present
                || rows_per_strip == 0
                || info.height % rows_per_strip != 0);
        let x_start = checked_row_bytes(x, 1, bytes_per_sample)?;
        let x_len = checked_row_bytes(w, 1, bytes_per_sample)?;
        let out_len =
            checked_mul_usize(h as usize, x_len, "TIFF cropped output length").and_then(|v| {
                checked_mul_usize(
                    v,
                    info.samples_per_pixel as usize,
                    "TIFF cropped output length",
                )
            })?;
        let mut out = checked_vec_with_capacity(out_len, "TIFF cropped output")?;
        let y_end = y
            .checked_add(h)
            .ok_or_else(|| BioFormatsError::Format("TIFF region y range overflows".into()))?;
        let jpeg2000_window = info.compression == Compression::Jpeg2000 && !packed_samples;

        for channel in 0..info.samples_per_pixel as usize {
            let stored_stride = if jpeg2000_window {
                x_len
            } else {
                channel_row_bytes
            };
            let channel_capacity =
                checked_mul_usize(h as usize, stored_stride, "TIFF channel row bytes")?;
            let mut channel_rows =
                checked_vec_with_capacity(channel_capacity, "TIFF channel rows")?;
            for strip in strip_window(y, y_end, rows_per_strip, strips_per_channel as usize) {
                let strip_start_row = checked_strip_start_row(strip, rows_per_strip)?;
                let strip_end_row = strip_start_row
                    .checked_add(rows_per_strip)
                    .unwrap_or(u32::MAX)
                    .min(info.height);

                let strip_idx = channel
                    .checked_mul(strips_per_channel as usize)
                    .and_then(|v| v.checked_add(strip))
                    .ok_or_else(|| BioFormatsError::Format("TIFF strip index overflows".into()))?;
                if strip_idx >= info.strip_offsets.len()
                    || strip_idx >= info.strip_byte_counts.len()
                {
                    continue;
                }
                let offset = info.strip_offsets[strip_idx];
                let mut byte_count = info.strip_byte_counts[strip_idx] as usize;
                if lzw_double_byte_counts {
                    let doubled = byte_count.saturating_mul(2);
                    let remaining = file
                        .parser
                        .reader
                        .seek(SeekFrom::End(0))
                        .ok()
                        .map(|end| end.saturating_sub(offset) as usize)
                        .unwrap_or(doubled);
                    byte_count = doubled.min(remaining);
                }
                let strip_rows = strip_end_row - strip_start_row;
                let expected = checked_mul_usize(
                    strip_rows as usize,
                    channel_row_bytes,
                    "TIFF strip byte count",
                )?;
                let row_start = y.saturating_sub(strip_start_row) as usize;
                let row_end = y_end.saturating_sub(strip_start_row).min(strip_rows) as usize;
                // JPEG 2000 strips decode only the requested window, so
                // channel_rows holds w-wide rows.
                let window = jpeg2000_window.then_some((
                    x,
                    row_start as u32,
                    w,
                    (row_end - row_start) as u32,
                ));
                let strip_data = if let Some(mut compressed) =
                    get_tile_bytes_or_zero(&mut file.parser.reader, offset, byte_count)?
                {
                    apply_fill_order(&mut compressed, info.fill_order, info.compression);
                    let mut decoded = decompress_with_jpeg2000_reduce(
                        &compressed,
                        info.compression,
                        expected,
                        info.predictor,
                        1,
                        info.decoded_bits(),
                        info.width,
                        strip_rows,
                        file.parser.little_endian,
                        info.jpeg_tables.as_deref(),
                        info.nikon_compression_options.as_ref(),
                        jpeg_color_for(info),
                        info.jpeg2000_reduce,
                        info.t4_options,
                        window,
                    )?;
                    if window.is_some() {
                        channel_rows.extend_from_slice(&decoded);
                        continue;
                    }
                    if info.compression != Compression::Nikon {
                        normalize_decompressed_block(&mut decoded, expected);
                    } else {
                        decoded.truncate(expected);
                    }
                    decoded
                } else if window.is_some() {
                    channel_rows.resize(channel_rows.len() + (row_end - row_start) * x_len, 0);
                    continue;
                } else {
                    vec![0; expected]
                };
                for row in row_start..row_end {
                    let rs = checked_mul_usize(row, channel_row_bytes, "TIFF strip row offset")?;
                    let re = rs.checked_add(channel_row_bytes).ok_or_else(|| {
                        BioFormatsError::Format("TIFF strip row range overflows".into())
                    })?;
                    if let Some(row_data) = strip_data.get(rs..re) {
                        channel_rows.extend_from_slice(row_data);
                    } else if info.compression != Compression::Nikon {
                        return Err(BioFormatsError::InvalidData(format!(
                            "TIFF strip {strip_idx} row {row} is outside decoded data"
                        )));
                    }
                }
            }

            if packed_samples {
                let mut unpacked = unpack_bytes_packed(
                    &channel_rows,
                    info.width,
                    h,
                    1,
                    info.decoded_bits(),
                    file.parser.little_endian,
                    x..x + w,
                )?;
                apply_photometric(&mut unpacked, info, file.parser.little_endian);
                out.extend_from_slice(&unpacked);
                continue;
            }

            apply_photometric(&mut channel_rows, info, file.parser.little_endian);

            if jpeg2000_window
                && !(x == 0 && w == info.width)
                && channel_rows.len() != h as usize * x_len
            {
                return Err(BioFormatsError::InvalidData(format!(
                    "TIFF decoded channel {channel} window is missing rows"
                )));
            }
            if (x == 0 && w == info.width) || jpeg2000_window {
                out.extend_from_slice(&channel_rows);
            } else {
                let full_row = channel_row_bytes;
                let x_end = x_start
                    .checked_add(x_len)
                    .ok_or_else(|| BioFormatsError::Format("TIFF crop x range overflows".into()))?;
                for row in 0..h as usize {
                    let row_start = checked_mul_usize(row, full_row, "TIFF channel row offset")?;
                    let row_end = row_start.checked_add(full_row).ok_or_else(|| {
                        BioFormatsError::Format("TIFF channel row range overflows".into())
                    })?;
                    let src = channel_rows.get(row_start..row_end).ok_or_else(|| {
                        BioFormatsError::InvalidData(format!(
                            "TIFF decoded channel {channel} row {row} is missing"
                        ))
                    })?;
                    out.extend_from_slice(src.get(x_start..x_end).ok_or_else(|| {
                        BioFormatsError::Format("TIFF crop range is outside decoded row".into())
                    })?);
                }
            }
        }

        Ok(out)
    }

    fn get_tiled_samples(
        &mut self,
        info: &IfdInfo,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        _plane_byte_len: usize,
    ) -> Result<Vec<u8>> {
        if info.planar_config == 2 && info.samples_per_pixel > 1 {
            return self.get_planar_tiled_samples(info, x, y, w, h);
        }

        // JPEG/JPEG-XR-compressed YCbCr tiles decode to chunky RGB inside the
        // codec; fall through to the generic chunky-RGB tile path. Only
        // non-codec YCbCr uses the manual TIFF YCbCr (tag 529/532) conversion.
        if info.photometric == Photometric::YCbCr && !ycbcr_decoded_by_jpeg(info) {
            if is_unsupported_ycbcr(info) {
                return Err(BioFormatsError::UnsupportedFormat(
                    "Only 8-bit chunky non-JPEG TIFF YCbCr is supported".into(),
                ));
            }
            return self.get_ycbcr_tiled_samples(info, x, y, w, h);
        }
        let planarize_rgb = should_planarize_chunky_rgb(info, self.path.as_deref());

        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let bytes_per_sample = (info.decoded_bits() as u32 + 7) / 8;
        let effective_spp = info.samples_per_pixel as u32;
        let tile_stride =
            checked_packed_row_bytes(info.tile_width, effective_spp, info.decoded_bits())?;
        let raw_tile_data_bytes =
            checked_mul_usize(tile_stride, info.tile_height as usize, "TIFF tile bytes")?;
        let tiles_across = info.width.div_ceil(info.tile_width);

        let tx_start = x / info.tile_width;
        let tx_end = (x + w).div_ceil(info.tile_width);
        let ty_start = y / info.tile_height;
        let ty_end = (y + h).div_ceil(info.tile_height);

        let out_row_bytes = checked_row_bytes(w, effective_spp, bytes_per_sample)?;
        let len = checked_mul_usize(h as usize, out_row_bytes, "TIFF tiled crop")?;
        let mut out = checked_vec_with_capacity(len, "TIFF tiled crop")?;
        out.resize(len, 0);
        let jpeg2000_window =
            info.compression == Compression::Jpeg2000 && info.decoded_bits() % 8 == 0;

        for ty in ty_start..ty_end {
            for tx in tx_start..tx_end {
                let tile_idx = (ty * tiles_across + tx) as usize;
                if tile_idx >= info.tile_offsets.len() {
                    continue;
                }
                let offset = info.tile_offsets[tile_idx];
                let byte_count = info.tile_byte_counts[tile_idx] as usize;
                // A JPEG 2000 tile decodes only the part of it the request
                // covers (the rectangle copy_tile_overlap copies).
                let (tile_x0, tile_y0) = (tx * info.tile_width, ty * info.tile_height);
                let window = jpeg2000_window.then(|| {
                    let (sx, sy) = (x.saturating_sub(tile_x0), y.saturating_sub(tile_y0));
                    let (dx, dy) = (tile_x0.saturating_sub(x), tile_y0.saturating_sub(y));
                    let width = (info.tile_width - sx).min(w - dx);
                    let height = (info.tile_height - sy).min(h - dy);
                    (sx, sy, width, height)
                });
                let tile_data = if let Some(mut compressed) =
                    get_tile_bytes_or_zero(&mut file.parser.reader, offset, byte_count)?
                {
                    apply_fill_order(&mut compressed, info.fill_order, info.compression);
                    let mut decoded = decompress_with_jpeg2000_reduce(
                        &compressed,
                        info.compression,
                        raw_tile_data_bytes,
                        info.predictor,
                        effective_spp as u16,
                        info.decoded_bits(),
                        info.tile_width,
                        info.tile_height,
                        file.parser.little_endian,
                        info.jpeg_tables.as_deref(),
                        info.nikon_compression_options.as_ref(),
                        jpeg_color_for(info),
                        info.jpeg2000_reduce,
                        info.t4_options,
                        window,
                    )?;
                    if window.is_none() {
                        normalize_decompressed_block(&mut decoded, raw_tile_data_bytes);
                    }
                    decoded
                } else if let Some((_, _, width, height)) = window {
                    let row = checked_row_bytes(width, effective_spp, bytes_per_sample)?;
                    vec![0; row * height as usize]
                } else {
                    vec![0; raw_tile_data_bytes]
                };
                copy_tile_overlap(
                    info,
                    &tile_data,
                    effective_spp,
                    file.parser.little_endian,
                    (tile_x0, tile_y0),
                    (x, y, w, h),
                    window.is_some(),
                    &mut out,
                )?;
            }
        }

        if planarize_rgb {
            split_channels(
                &out,
                w,
                h,
                effective_spp,
                bytes_per_sample,
                "TIFF RGB output",
            )
        } else {
            Ok(out)
        }
    }

    /// Read a tiled, subsampled YCbCr plane (chunky, 8-bit, non-JPEG), decoding
    /// each tile to planar RGB and assembling planar R, G, B output. Mirrors the
    /// YCbCr handling in Java's TiffParser.getTile + unpackBytes.
    fn get_ycbcr_tiled_samples(
        &mut self,
        info: &IfdInfo,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let tiles_across = (info.width + info.tile_width - 1) / info.tile_width;
        // Each YCbCr tile stores subsampled blocks: (subX*subY) luma + 2 chroma.
        let tile_data_bytes =
            ycbcr_strip_bytes(info.tile_width, info.tile_height, info.ycbcr_subsampling);

        let tx_start = x / info.tile_width;
        let tx_end = (x + w + info.tile_width - 1) / info.tile_width;
        let ty_start = y / info.tile_height;
        let ty_end = (y + h + info.tile_height - 1) / info.tile_height;

        // Planar RGB output for the requested region.
        let plane_size = (w * h) as usize;
        let mut r_out = vec![0u8; plane_size];
        let mut g_out = vec![0u8; plane_size];
        let mut b_out = vec![0u8; plane_size];

        for ty in ty_start..ty_end {
            for tx in tx_start..tx_end {
                let tile_idx = (ty * tiles_across + tx) as usize;
                if tile_idx >= info.tile_offsets.len() || tile_idx >= info.tile_byte_counts.len() {
                    continue;
                }
                let offset = info.tile_offsets[tile_idx];
                let byte_count = info.tile_byte_counts[tile_idx] as usize;
                let Some(mut compressed) =
                    get_tile_bytes_or_zero(&mut file.parser.reader, offset, byte_count)?
                else {
                    continue;
                };
                apply_fill_order(&mut compressed, info.fill_order, info.compression);
                let mut tile_data = decompress_with_jpeg2000_reduce(
                    &compressed,
                    info.compression,
                    tile_data_bytes,
                    info.predictor,
                    info.samples_per_pixel,
                    info.decoded_bits(),
                    info.tile_width,
                    info.tile_height,
                    file.parser.little_endian,
                    info.jpeg_tables.as_deref(),
                    info.nikon_compression_options.as_ref(),
                    jpeg_color_for(info),
                    info.jpeg2000_reduce,
                    info.t4_options,
                    None,
                )?;
                normalize_decompressed_block(&mut tile_data, tile_data_bytes);

                // Decode the tile's YCbCr blocks to planar RGB at tile resolution.
                let rgb = decode_ycbcr_chunky(
                    &tile_data,
                    info.tile_width,
                    info.tile_height,
                    info.ycbcr_subsampling,
                    info.ycbcr_coefficients,
                    info.ycbcr_reference_black_white,
                )?;
                let tile_plane = (info.tile_width * info.tile_height) as usize;
                let r_plane = &rgb[0..tile_plane];
                let g_plane = &rgb[tile_plane..2 * tile_plane];
                let b_plane = &rgb[2 * tile_plane..3 * tile_plane];

                let tile_x0 = tx * info.tile_width;
                let tile_y0 = ty * info.tile_height;
                let src_x = x.saturating_sub(tile_x0) as usize;
                let src_y = y.saturating_sub(tile_y0) as usize;
                let dst_x = tile_x0.saturating_sub(x) as usize;
                let dst_y = tile_y0.saturating_sub(y) as usize;
                let copy_w = ((info.tile_width - src_x as u32).min(w - dst_x as u32)) as usize;
                let copy_h = ((info.tile_height - src_y as u32).min(h - dst_y as u32)) as usize;
                let tw = info.tile_width as usize;
                let ow = w as usize;

                for row in 0..copy_h {
                    let src_off = (src_y + row) * tw + src_x;
                    let dst_off = (dst_y + row) * ow + dst_x;
                    r_out[dst_off..dst_off + copy_w]
                        .copy_from_slice(&r_plane[src_off..src_off + copy_w]);
                    g_out[dst_off..dst_off + copy_w]
                        .copy_from_slice(&g_plane[src_off..src_off + copy_w]);
                    b_out[dst_off..dst_off + copy_w]
                        .copy_from_slice(&b_plane[src_off..src_off + copy_w]);
                }
            }
        }

        let mut out = Vec::with_capacity(plane_size * 3);
        out.extend_from_slice(&r_out);
        out.extend_from_slice(&g_out);
        out.extend_from_slice(&b_out);
        Ok(out)
    }

    fn get_planar_tiled_samples(
        &mut self,
        info: &IfdInfo,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        let bytes_per_sample = (info.decoded_bits() as u32 + 7) / 8;
        let tile_stride = checked_packed_row_bytes(info.tile_width, 1, info.decoded_bits())?;
        let tile_data_bytes =
            checked_mul_usize(tile_stride, info.tile_height as usize, "TIFF tile bytes")?;
        let tiles_across = info.width.div_ceil(info.tile_width);
        let tiles_down = info.height.div_ceil(info.tile_height);
        let tiles_per_channel = (tiles_across * tiles_down) as usize;

        let tx_start = x / info.tile_width;
        let tx_end = (x + w).div_ceil(info.tile_width);
        let ty_start = y / info.tile_height;
        let ty_end = (y + h).div_ceil(info.tile_height);

        let out_row_bytes = checked_row_bytes(w, 1, bytes_per_sample)?;
        let channel_len = checked_mul_usize(h as usize, out_row_bytes, "TIFF tile channel")?;
        let len = checked_mul_usize(
            channel_len,
            info.samples_per_pixel as usize,
            "TIFF tiled crop",
        )?;
        let mut out = checked_vec_with_capacity(len, "TIFF tiled crop")?;
        out.resize(len, 0);
        let jpeg2000_window =
            info.compression == Compression::Jpeg2000 && info.decoded_bits() % 8 == 0;
        for (channel, channel_out) in out.chunks_exact_mut(channel_len).enumerate() {
            for ty in ty_start..ty_end {
                for tx in tx_start..tx_end {
                    let spatial_tile_idx = (ty * tiles_across + tx) as usize;
                    let tile_idx = channel * tiles_per_channel + spatial_tile_idx;
                    if tile_idx >= info.tile_offsets.len()
                        || tile_idx >= info.tile_byte_counts.len()
                    {
                        continue;
                    }
                    let offset = info.tile_offsets[tile_idx];
                    let byte_count = info.tile_byte_counts[tile_idx] as usize;
                    // A JPEG 2000 tile decodes only the part of it the
                    // request covers (the rectangle copy_tile_overlap copies).
                    let (tile_x0, tile_y0) = (tx * info.tile_width, ty * info.tile_height);
                    let window = jpeg2000_window.then(|| {
                        let (sx, sy) = (x.saturating_sub(tile_x0), y.saturating_sub(tile_y0));
                        let (dx, dy) = (tile_x0.saturating_sub(x), tile_y0.saturating_sub(y));
                        let width = (info.tile_width - sx).min(w - dx);
                        let height = (info.tile_height - sy).min(h - dy);
                        (sx, sy, width, height)
                    });
                    let tile_data = if let Some(mut compressed) =
                        get_tile_bytes_or_zero(&mut file.parser.reader, offset, byte_count)?
                    {
                        apply_fill_order(&mut compressed, info.fill_order, info.compression);
                        let mut decoded = decompress_with_jpeg2000_reduce(
                            &compressed,
                            info.compression,
                            tile_data_bytes,
                            info.predictor,
                            1,
                            info.decoded_bits(),
                            info.tile_width,
                            info.tile_height,
                            file.parser.little_endian,
                            info.jpeg_tables.as_deref(),
                            info.nikon_compression_options.as_ref(),
                            jpeg_color_for(info),
                            info.jpeg2000_reduce,
                            info.t4_options,
                            window,
                        )?;
                        if window.is_none() {
                            normalize_decompressed_block(&mut decoded, tile_data_bytes);
                        }
                        decoded
                    } else if let Some((_, _, width, height)) = window {
                        vec![0; checked_row_bytes(width, 1, bytes_per_sample)? * height as usize]
                    } else {
                        vec![0; tile_data_bytes]
                    };
                    copy_tile_overlap(
                        info,
                        &tile_data,
                        1,
                        file.parser.little_endian,
                        (tile_x0, tile_y0),
                        (x, y, w, h),
                        window.is_some(),
                        channel_out,
                    )?;
                }
            }
        }

        Ok(out)
    }

    /// Initialise from an external OME-XML document (a `companion.ome` file).
    /// The document itself contains no pixel data — every plane lives in a
    /// companion TIFF referenced via `<TiffData>/<UUID FileName>`. We open the
    /// first companion as the backing `TiffFile` so resolution/SubIFD machinery
    /// has something to read, and rely on `external_planes` for pixel access.
    fn init_from_external_ome_xml(&mut self, xml: &str, base_dir: Option<&Path>) -> Result<()> {
        if !is_ome_xml_description(xml) {
            return Err(BioFormatsError::Format(
                "companion.ome file does not contain OME-XML".into(),
            ));
        }
        // Locate the first companion TIFF so we can open a real TiffFile.
        let images = parse_ome_tiff_images(xml);
        let first_companion = images
            .iter()
            // Omitted images do not participate in plane mapping or UUID
            // resolution. Their stale filenames cannot back the reader.
            .filter(|img| !img.tiff_data.iter().any(|td| td.plane_count == Some(0)))
            .flat_map(|img| img.tiff_data.iter())
            .find_map(|td| td.filename.as_deref())
            .and_then(|name| resolve_companion_path(base_dir, name))
            .ok_or_else(|| {
                BioFormatsError::Format(
                    "companion.ome references no resolvable companion TIFF".into(),
                )
            })?;

        let f = File::open(&first_companion).map_err(BioFormatsError::Io)?;
        let parser = TiffParser::new(TiffStream::File(BufReader::new(f)))?;
        let little_endian = parser.little_endian;
        let mut tf = TiffFile {
            sub_indices: HashMap::new(),
            range_file_len: None,
            parser,
            ifds: Vec::new(),
        };
        tf.ifds = tf.parser.read_ifds()?;

        self.ome_xml = Some(xml.to_string());
        // Pass an empty IFD slice so every plane is resolved as external; the
        // backing `tf` only needs to exist for the reader to stay initialised.
        let series = Self::build_ome_series(&[], xml, little_endian, base_dir, None)?
            .ok_or_else(|| BioFormatsError::Format("companion.ome has no usable images".into()))?;
        self.series = series;
        self.file = Some(tf);
        self.current_series = 0;
        self.current_resolution = 0;
        self.current_public_series = 0;
        self.current_resolution_metadata = None;
        self.parse_sub_ifds()
    }
}

/// Java `BaseTiffReader.DATE_FORMATS`.
pub const DATE_FORMATS: [&str; 6] = [
    "yyyy:MM:dd HH:mm:ss",
    "dd/MM/yyyy HH:mm:ss",
    "MM/dd/yyyy hh:mm:ss aa",
    "yyyyMMdd HH:mm:ss",
    "yyyy/MM/dd HH:mm:ss",
    "yyyy-MM-dd'T'HH:mm:ssZ",
];

fn is_interleaved_rgb(info: &IfdInfo) -> bool {
    info.samples_per_pixel <= 1
}

/// Java `BaseTiffReader.getResolutionUnitFromComment`: group 2 of
/// `(.*)unit=(\w+)(.*)` (DOTALL), so the last `unit=` followed by an ASCII
/// word character, and that run of word characters.
fn get_resolution_unit_from_comment(ifd: &Ifd) -> Option<&str> {
    let comment = ifd.get_str(crate::tiff::ifd::tag::IMAGE_DESCRIPTION)?;
    if comment.trim().is_empty() {
        return None;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    comment.rmatch_indices("unit=").find_map(|(at, key)| {
        let value = &comment[at + key.len()..];
        let len = value.bytes().take_while(|b| is_word(*b)).count();
        (len > 0).then(|| &value[..len])
    })
}

fn should_planarize_chunky_rgb(info: &IfdInfo, _path: Option<&Path>) -> bool {
    info.planar_config == 1 && info.samples_per_pixel > 1
}

fn finish_get_samples(
    data: Vec<u8>,
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    bytes_per_sample: u32,
    planarize: bool,
    context: &str,
) -> Result<Vec<u8>> {
    if planarize {
        split_channels(
            &data,
            width,
            height,
            samples_per_pixel,
            bytes_per_sample,
            context,
        )
    } else {
        Ok(data)
    }
}

fn split_channels(
    data: &[u8],
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    bytes_per_sample: u32,
    context: &str,
) -> Result<Vec<u8>> {
    let pixels = checked_mul_usize(width as usize, height as usize, context)?;
    let channels = samples_per_pixel as usize;
    let bps = bytes_per_sample as usize;
    if channels <= 1 || bps == 0 || pixels == 0 {
        return Ok(data.to_vec());
    }
    let expected = pixels
        .checked_mul(channels)
        .and_then(|v| v.checked_mul(bps))
        .ok_or_else(|| BioFormatsError::Format(format!("{context} length overflows")))?;
    if data.len() != expected {
        return Ok(data.to_vec());
    }
    let mut out = checked_vec_with_capacity(expected, context)?;
    out.resize(expected, 0);
    let plane = pixels
        .checked_mul(bps)
        .ok_or_else(|| BioFormatsError::Format(format!("{context} plane length overflows")))?;
    for pixel in 0..pixels {
        for channel in 0..channels {
            let src = (pixel * channels + channel) * bps;
            let dst = channel * plane + pixel * bps;
            out[dst..dst + bps].copy_from_slice(&data[src..src + bps]);
        }
    }
    Ok(out)
}

// TIFF Technical Note 3 uses a 5/10 or 7/16 exponent/fraction layout.
// Rebase the exponent exactly, including subnormal values and signed zero.
fn expand_tiff_float(raw: u32, bits: u16) -> u32 {
    let (mantissa, exponent) = if bits == 16 { (10, 5) } else { (16, 7) };
    let sign = (raw >> (bits - 1)) << 31;
    let max_exp = (1u32 << exponent) - 1;
    let bias_delta = 127 - (max_exp >> 1);
    let mut exp = (raw >> mantissa) & max_exp;
    let mut fraction = raw & ((1 << mantissa) - 1);
    if exp == max_exp {
        exp = 255;
    } else if exp != 0 {
        exp += bias_delta;
    } else if fraction != 0 {
        let shift = mantissa + 1 - (32 - fraction.leading_zeros());
        fraction = (fraction << shift) ^ (1 << mantissa);
        exp = bias_delta + 1 - shift;
    }
    sign | (exp << 23) | (fraction << (23 - mantissa))
}

fn widen_samples(data: Vec<u8>, info: &IfdInfo, le: bool) -> Result<Vec<u8>> {
    let width = usize::from(info.bits_per_sample.div_ceil(8));
    let size = checked_mul_usize(data.len() / width, 4, "TIFF widened samples")?;
    let mut out = checked_vec_with_capacity(size, "TIFF widened samples")?;
    for bytes in data.chunks_exact(width) {
        let mut word = [0; 4];
        let raw = if le {
            word[..width].copy_from_slice(bytes);
            u32::from_le_bytes(word)
        } else {
            word[4 - width..].copy_from_slice(bytes);
            u32::from_be_bytes(word)
        };
        let expanded = match info.sample_format {
            3 => expand_tiff_float(raw, info.bits_per_sample),
            2 => {
                let shift = 32 - info.bits_per_sample;
                (((raw << shift) as i32) >> shift) as u32
            }
            _ => raw,
        };
        out.extend(if le {
            expanded.to_le_bytes()
        } else {
            expanded.to_be_bytes()
        });
    }
    Ok(out)
}

fn pixel_type_from_bps_format(
    bps: u16,
    sample_format: u16,
) -> crate::common::pixel_type::PixelType {
    use crate::common::pixel_type::PixelType;
    // 1-bit bilevel pixels are exposed as a packed Bit plane (handled specially
    // by the sub-byte unpacking path), so keep that case before rounding.
    if bps == 1 {
        return PixelType::Bit;
    }
    // Mirror Java IFD.getPixelType: round the bit depth UP to the next multiple
    // of 8 before mapping, so 9-15 bit samples (unpacked at ceil(bits/8) bytes)
    // report a PixelType consistent with that byte stride. 24-bit non-float data
    // is promoted to 32-bit as Java does; 24-bit float maps to FLOAT.
    let mut rounded = bps;
    while rounded % 8 != 0 {
        rounded += 1;
    }
    if rounded == 24 && sample_format != 3 {
        rounded = 32;
    }
    match (rounded, sample_format) {
        (8, 2) => PixelType::Int8,
        (8, _) => PixelType::Uint8,
        (16, 3) => PixelType::Float32,
        (16, 2) => PixelType::Int16,
        (16, _) => PixelType::Uint16,
        (24, _) => PixelType::Float32,
        (32, 2) => PixelType::Int32,
        (32, 3) => PixelType::Float32,
        (32, _) => PixelType::Uint32,
        (64, 3) => PixelType::Float64,
        _ => PixelType::Uint8,
    }
}

fn validate_region(info: &IfdInfo, x: u32, y: u32, w: u32, h: u32) -> Result<()> {
    if w == 0 || h == 0 {
        return Err(BioFormatsError::Format(
            "TIFF region width and height must be non-zero".into(),
        ));
    }

    let x_end = x
        .checked_add(w)
        .ok_or_else(|| BioFormatsError::Format("TIFF region x range overflows".into()))?;
    let y_end = y
        .checked_add(h)
        .ok_or_else(|| BioFormatsError::Format("TIFF region y range overflows".into()))?;

    if x >= info.width || x_end > info.width || y >= info.height || y_end > info.height {
        return Err(BioFormatsError::Format(format!(
            "TIFF region x={x}, y={y}, w={w}, h={h} is outside image bounds {}x{}",
            info.width, info.height
        )));
    }

    Ok(())
}

fn synthesize_byte_counts(
    width: u32,
    height: u32,
    samples_per_pixel: u16,
    planar_config: u16,
    bits_per_sample: u16,
    block_count: usize,
) -> Result<Vec<u64>> {
    if block_count == 0 {
        return Ok(Vec::new());
    }
    let bytes_per_sample = u64::from(bits_per_sample).div_ceil(8).max(1);
    let samples = if planar_config == 2 {
        1u64
    } else {
        samples_per_pixel as u64
    };
    let image_size = (width as u64)
        .checked_mul(height as u64)
        .and_then(|v| v.checked_mul(bytes_per_sample))
        .and_then(|v| v.checked_mul(samples))
        .ok_or_else(|| BioFormatsError::Format("TIFF synthesized byte counts overflow".into()))?;
    let count = image_size / block_count as u64;
    Ok(vec![count; block_count])
}

fn get_tile_bytes_or_zero<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    byte_count: usize,
) -> Result<Option<Vec<u8>>> {
    if byte_count == 0 {
        return Ok(None);
    }
    let end = reader.seek(SeekFrom::End(0)).map_err(BioFormatsError::Io)?;
    if offset >= end {
        return Ok(None);
    }
    let available = end.saturating_sub(offset).min(byte_count as u64) as usize;
    let mut buf = vec![0; byte_count];
    reader
        .seek(SeekFrom::Start(offset))
        .map_err(BioFormatsError::Io)?;
    reader
        .read_exact(&mut buf[..available])
        .map_err(BioFormatsError::Io)?;
    Ok(Some(buf))
}

/// Read only JP2 box headers and codestream marker headers up to COD.
/// The first strip may contain the entire image. Do not copy the other
/// offsets or materialize the compressed image during metadata discovery.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Jpeg2000Layout {
    levels: u8,
    x0: u32,
    y0: u32,
}

// Each TIFF tile or strip is an independent JPEG 2000 grid. Reduce
// its endpoints separately, including the visible part of the last block.
fn reduced_grid(length: u32, block: u32, origin: u32, level: u8) -> (u32, u32) {
    let block = block.max(1);
    let scale = 1u64 << level.min(32);
    let start = u64::from(origin);
    let reduced =
        |n: u32| ((start + u64::from(n)).div_ceil(scale) - start.div_ceil(scale)).max(1) as u32;
    let full = length.saturating_sub(1) / block;
    let step = reduced(block);
    (full * step + reduced(length - full * block), step)
}

fn jpeg2000_layout_from_tiff_ifd<R: Read + Seek>(
    reader: &mut R,
    ifd: &Ifd,
) -> Result<Option<Jpeg2000Layout>> {
    let (offset_tag, count_tag) = if ifd.is_tiled() {
        (tag::TILE_OFFSETS, tag::TILE_BYTE_COUNTS)
    } else {
        (tag::STRIP_OFFSETS, tag::STRIP_BYTE_COUNTS)
    };
    let (Some(offset), Some(count)) = (ifd.get_u64(offset_tag), ifd.get_u64(count_tag)) else {
        return Ok(None);
    };
    let end = reader
        .seek(SeekFrom::End(0))?
        .min(offset.saturating_add(count));
    let mut pos = offset;
    let mut remaining = end.saturating_sub(pos);
    if remaining < 8 {
        return Ok(None);
    }
    reader.seek(SeekFrom::Start(pos))?;
    let mut header = [0; 8];
    reader.read_exact(&mut header)?;
    if header.starts_with(&[0xff, 0x4f]) {
        reader.seek(SeekFrom::Current(-6))?;
        remaining -= 2;
    } else {
        loop {
            let size = u32::from_be_bytes(header[..4].try_into().unwrap());
            let (len, prefix) = match size {
                0 => (remaining, 8),
                1 if remaining >= 16 => {
                    let mut extended = [0; 8];
                    reader.read_exact(&mut extended)?;
                    (u64::from_be_bytes(extended), 16)
                }
                _ => (u64::from(size), 8),
            };
            if len < prefix || len > remaining {
                return Ok(None);
            }
            if &header[4..] == b"jp2c" {
                remaining = len - prefix;
                if remaining < 2 {
                    return Ok(None);
                }
                let mut soc = [0; 2];
                reader.read_exact(&mut soc)?;
                if soc != [0xff, 0x4f] {
                    return Ok(None);
                }
                remaining -= 2;
                break;
            }
            remaining -= len;
            if remaining < 8 {
                return Ok(None);
            }
            pos += len;
            reader.seek(SeekFrom::Start(pos))?;
            reader.read_exact(&mut header)?;
        }
    }

    let mut layout = Jpeg2000Layout::default();
    while remaining >= 4 {
        let mut marker = [0; 4];
        reader.read_exact(&mut marker)?;
        if marker[0] != 0xff || matches!(marker[1], 0x90 | 0x93 | 0xd9) {
            break;
        }
        let len = u16::from_be_bytes([marker[2], marker[3]]);
        if len < 2 || u64::from(len) + 2 > remaining {
            break;
        }
        if marker[1] == 0x52 {
            if len < 8 {
                break;
            }
            let mut coding_style = [0; 6];
            reader.read_exact(&mut coding_style)?;
            // ISO 15444-1 allows at most 32 decomposition levels and
            // OpenJPEG rejects more. Do not clone directories per level
            // for a value that can never decode.
            if coding_style[5] > 32 {
                return Ok(None);
            }
            layout.levels = coding_style[5];
            return Ok(Some(layout));
        }
        remaining -= u64::from(len) + 2;
        if marker[1] == 0x51 && len >= 20 {
            // SIZ: Rsiz, Xsiz, Ysiz, XOsiz, YOsiz.
            let mut siz = [0; 18];
            reader.read_exact(&mut siz)?;
            layout.x0 = u32::from_be_bytes(siz[10..14].try_into().unwrap());
            layout.y0 = u32::from_be_bytes(siz[14..18].try_into().unwrap());
            reader.seek(SeekFrom::Current(i64::from(len) - 20))?;
        } else {
            reader.seek(SeekFrom::Current(i64::from(len) - 2))?;
        }
    }
    Ok(None)
}

fn normalize_decompressed_block(decoded: &mut Vec<u8>, expected: usize) {
    if decoded.len() < expected {
        decoded.resize(expected, 0);
    } else {
        decoded.truncate(expected);
    }
}

fn validate_tiff_storage(
    width: u32,
    height: u32,
    samples_per_pixel: u16,
    planar_config: u16,
    is_tiled: bool,
    tile_width: u32,
    tile_height: u32,
    rows_per_strip: u32,
    strip_offsets: &[u64],
    strip_byte_counts: &[u64],
    tile_offsets: &[u64],
    tile_byte_counts: &[u64],
) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(BioFormatsError::Format(
            "TIFF ImageWidth and ImageLength must be non-zero".into(),
        ));
    }
    if samples_per_pixel == 0 {
        return Err(BioFormatsError::Format(
            "TIFF SamplesPerPixel must be non-zero".into(),
        ));
    }

    let planes = if planar_config == 2 {
        samples_per_pixel as usize
    } else {
        1
    };

    if is_tiled {
        if tile_width == 0 {
            return Err(BioFormatsError::Format(
                "TIFF TileWidth is required and must be non-zero".into(),
            ));
        }
        if tile_height == 0 {
            return Err(BioFormatsError::Format(
                "TIFF TileLength is required and must be non-zero".into(),
            ));
        }
        if tile_offsets.is_empty() {
            return Err(BioFormatsError::Format("TIFF missing TileOffsets".into()));
        }
        if tile_byte_counts.is_empty() {
            return Err(BioFormatsError::Format(
                "TIFF missing TileByteCounts".into(),
            ));
        }
        if tile_offsets.len() != tile_byte_counts.len() {
            return Err(BioFormatsError::Format(format!(
                "TIFF TileOffsets count {} does not match TileByteCounts count {}",
                tile_offsets.len(),
                tile_byte_counts.len()
            )));
        }

        let tiles_across = div_ceil_u32(width, tile_width) as usize;
        let tiles_down = div_ceil_u32(height, tile_height) as usize;
        let expected = tiles_across
            .checked_mul(tiles_down)
            .and_then(|v| v.checked_mul(planes))
            .ok_or_else(|| BioFormatsError::Format("TIFF tile count overflows usize".into()))?;
        // Java (IFD.getTileOffsets/getTileByteCounts) errors only when there are
        // *too few* entries; some writers pad with extra trailing offsets, which
        // the tile read loop simply never indexes. Tolerate the extras.
        if tile_offsets.len() < expected {
            return Err(BioFormatsError::Format(format!(
                "TIFF TileOffsets/TileByteCounts count {} is fewer than expected tile count {}",
                tile_offsets.len(),
                expected
            )));
        }
    } else {
        if rows_per_strip == 0 {
            return Err(BioFormatsError::Format(
                "TIFF RowsPerStrip is required and must be non-zero".into(),
            ));
        }
        if strip_offsets.is_empty() {
            return Err(BioFormatsError::Format("TIFF missing StripOffsets".into()));
        }
        if strip_byte_counts.is_empty() {
            return Err(BioFormatsError::Format(
                "TIFF missing StripByteCounts".into(),
            ));
        }
        if strip_offsets.len() != strip_byte_counts.len() {
            return Err(BioFormatsError::Format(format!(
                "TIFF StripOffsets count {} does not match StripByteCounts count {}",
                strip_offsets.len(),
                strip_byte_counts.len()
            )));
        }

        let strips_per_plane = div_ceil_u32(height, rows_per_strip) as usize;
        let expected = strips_per_plane
            .checked_mul(planes)
            .ok_or_else(|| BioFormatsError::Format("TIFF strip count overflows usize".into()))?;
        // Java (IFD.getStripOffsets/getStripByteCounts) errors only when there are
        // *too few* entries; extra trailing strip offsets (writer padding) are
        // skipped by the strip read loop's row-range bounds check. Tolerate them.
        if strip_offsets.len() < expected {
            return Err(BioFormatsError::Format(format!(
                "TIFF StripOffsets/StripByteCounts count {} is fewer than expected strip count {}",
                strip_offsets.len(),
                expected
            )));
        }
    }

    Ok(())
}

fn div_ceil_u32(value: u32, divisor: u32) -> u32 {
    value / divisor + u32::from(value % divisor != 0)
}

/// Reverse the bit order within each byte if `FillOrder == 2` for a compression
/// scheme that Java's `TiffParser` bit-reverses (CCITT/fax and Deflate streams).
/// Mirrors `tile[i] = (byte) (Integer.reverse(tile[i]) >> 24)`.
fn apply_fill_order(data: &mut [u8], fill_order: u16, compression: Compression) {
    if fill_order == 2 && compression.reverses_bits_on_fill_order_2() {
        for b in data.iter_mut() {
            *b = b.reverse_bits();
        }
    }
}

fn ome_uuid_value(body: &str) -> Option<String> {
    use quick_xml::events::Event;
    // Most UUIDs are plain text. XML character data can also be split
    // across comments, CDATA and character references.
    if !body.contains('<') {
        let value = crate::common::xml::decode_xml_escaped_str(body.trim());
        return (!value.is_empty()).then_some(value);
    }
    let mut reader = quick_xml::Reader::from_str(body);
    let mut value = String::new();
    loop {
        match reader.read_event().ok()? {
            Event::Text(text) => value.push_str(&text.decode().ok()?),
            Event::CData(text) => value.push_str(&text.decode().ok()?),
            Event::GeneralRef(reference) => {
                value.push_str(&crate::common::xml::decode_xml_ref(&reference)?);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn parse_ome_tiff_images(xml: &str) -> Vec<OmeTiffImage> {
    let mut images = Vec::new();
    let image_positions = start_tag_positions(xml, "Image");

    for (image_idx, &image_pos) in image_positions.iter().enumerate() {
        let image_end = image_positions
            .get(image_idx + 1)
            .copied()
            .unwrap_or(xml.len());
        let image_xml = &xml[image_pos..image_end];
        let Some(pixels_rel) = start_tag_positions(image_xml, "Pixels").first().copied() else {
            continue;
        };
        let pixels_tag = start_tag_at(image_xml, pixels_rel);

        let size_x = parse_u32_attr(pixels_tag, "SizeX").unwrap_or(0);
        let size_y = parse_u32_attr(pixels_tag, "SizeY").unwrap_or(0);
        let size_z = parse_u32_attr(pixels_tag, "SizeZ").unwrap_or(1);
        let size_c = parse_u32_attr(pixels_tag, "SizeC").unwrap_or(1);
        let size_t = parse_u32_attr(pixels_tag, "SizeT").unwrap_or(1);
        if size_x == 0 || size_y == 0 {
            continue;
        }

        let dimension_order = xml_attr(pixels_tag, "DimensionOrder")
            .as_deref()
            .map(parse_dimension_order)
            .unwrap_or_default();
        let (pixel_type, type_bits) = xml_attr(pixels_tag, "Type")
            .as_deref()
            .map(parse_ome_pixel_type)
            .unwrap_or((PixelType::Uint8, 8));
        // Java OMETiffReader.initFile:1250-1252 overrides m.bitsPerPixel with the
        // Pixels SignificantBits attribute when present, falling back to the
        // pixel-type default otherwise.
        let bits_per_pixel = parse_u32_attr(pixels_tag, "SignificantBits")
            .filter(|&b| b > 0 && b <= u8::MAX as u32)
            .map(|b| b as u8)
            .unwrap_or(type_bits);

        let pixels_end =
            matching_end_tag_start(image_xml, pixels_rel, "Pixels").unwrap_or(image_xml.len());
        let pixels_xml = &image_xml[pixels_rel..pixels_end];
        let samples_per_pixel = start_tag_positions(pixels_xml, "Channel")
            .into_iter()
            .filter_map(|pos| parse_u32_attr(start_tag_at(pixels_xml, pos), "SamplesPerPixel"))
            .next()
            .unwrap_or(1)
            .max(1);
        let effective_c = if samples_per_pixel > 1 && size_c % samples_per_pixel == 0 {
            size_c / samples_per_pixel
        } else {
            size_c
        }
        .max(1);

        let tiff_data = start_tag_positions(pixels_xml, "TiffData")
            .into_iter()
            .map(|pos| {
                let tag = start_tag_at(pixels_xml, pos);
                // Look for a nested <UUID FileName="..."> inside this TiffData;
                // when present the plane's pixels live in a companion TIFF.
                let body_start = pos + tag.len();
                let self_closing = tag.trim_end().ends_with("/>");
                let (filename, uuid) = if self_closing {
                    (None, None)
                } else {
                    let body_end = matching_end_tag_start(pixels_xml, pos, "TiffData")
                        .unwrap_or(pixels_xml.len());
                    let body = pixels_xml.get(body_start..body_end).unwrap_or("");
                    let uuid_pos = start_tag_positions(body, "UUID").into_iter().next();
                    let filename = uuid_pos
                        .map(|up| start_tag_at(body, up))
                        .and_then(|t| xml_attr(t, "FileName"))
                        .filter(|s| !s.trim().is_empty());
                    let uuid = uuid_pos.and_then(|up| {
                        let tag = start_tag_at(body, up);
                        let start = up + tag.len();
                        let end = matching_end_tag_start(body, up, "UUID")?;
                        ome_uuid_value(body.get(start..end)?)
                    });
                    (filename, uuid)
                };
                OmeTiffData {
                    ifd: parse_u32_attr(tag, "IFD").unwrap_or(0) as usize,
                    plane_count: parse_u32_attr(tag, "PlaneCount").map(|v| v as usize),
                    first_z: parse_u32_attr(tag, "FirstZ").unwrap_or(0),
                    first_c: parse_u32_attr(tag, "FirstC").unwrap_or(0),
                    first_t: parse_u32_attr(tag, "FirstT").unwrap_or(0),
                    filename,
                    uuid,
                }
            })
            .collect();

        images.push(OmeTiffImage {
            xml_index: image_idx,
            size_x,
            size_y,
            size_z,
            size_c,
            effective_c,
            size_t,
            pixel_type,
            bits_per_pixel,
            samples_per_pixel,
            dimension_order,
            tiff_data,
        });
    }

    images
}

/// OMETiffReader builds one UUID table across all images before mapping
/// planes. A UUID-only entry can precede the entry declaring its FileName.
struct CompanionPaths<'a> {
    by_name: HashMap<&'a str, Option<PathBuf>>,
    names_by_uuid: HashMap<&'a str, &'a str>,
}

impl<'a> CompanionPaths<'a> {
    fn new(
        images: &'a [OmeTiffImage],
        base_dir: Option<&Path>,
        current_path: Option<&Path>,
        current_uuid: Option<&str>,
    ) -> Result<Self> {
        let mut by_name = HashMap::new();
        let mut names_by_uuid = HashMap::new();
        let mut local = current_uuid;
        let mut has_unbound = false;
        for image in images {
            if image.tiff_data.iter().any(|td| td.plane_count == Some(0)) {
                continue;
            }
            for td in &image.tiff_data {
                let Some(name) = td.filename.as_deref() else {
                    has_unbound |= td.uuid.is_some();
                    continue;
                };
                // Repeated planes in one file need only one filesystem lookup.
                if let std::collections::hash_map::Entry::Vacant(slot) = by_name.entry(name) {
                    let path = match resolve_companion_path(base_dir, name) {
                        Some(path) if current_path.is_some_and(|cur| paths_equal(&path, cur)) => {
                            None
                        }
                        Some(path) => Some(path),
                        // A renamed local file is a fallback for this UUID
                        // only. Never cache it as an alias for other UUIDs.
                        None if td.uuid.as_deref() == current_uuid => continue,
                        None => {
                            let uuid = td
                                .uuid
                                .as_deref()
                                .map(|u| format!(" associated with UUID {u}"))
                                .unwrap_or_default();
                            return Err(BioFormatsError::Format(format!(
                                "Missing file {name}{uuid}."
                            )));
                        }
                    };
                    slot.insert(path);
                }
                if let Some(uuid) = td.uuid.as_deref() {
                    if by_name[name].is_none() {
                        local.get_or_insert(uuid);
                    }
                    if let Some(previous) = names_by_uuid.insert(uuid, name) {
                        if previous != name {
                            let same = match (&by_name[previous], &by_name[name]) {
                                (Some(a), Some(b)) => paths_equal(a, b),
                                (None, None) => true,
                                _ => false,
                            };
                            if !same {
                                return Err(BioFormatsError::Format(format!(
                                    "Inconsistent filenames for UUID {uuid}: {name} does not match {previous}."
                                )));
                            }
                        }
                    }
                }
            }
        }
        // A missing binding must not silently substitute this TIFF's IFD
        // for a different file's plane. With no root UUID, Java treats the
        // first unbound UUID as local. A standalone XML has no local IFD.
        if has_unbound {
            for image in images {
                if image.tiff_data.iter().any(|td| td.plane_count == Some(0)) {
                    continue;
                }
                for td in &image.tiff_data {
                    let Some(uuid) = td.uuid.as_deref() else {
                        continue;
                    };
                    if td.filename.is_none()
                        && !names_by_uuid.contains_key(uuid)
                        && (current_path.is_none() || *local.get_or_insert(uuid) != uuid)
                    {
                        return Err(BioFormatsError::Format(format!(
                            "Missing filename for UUID {uuid}."
                        )));
                    }
                }
            }
        }
        Ok(Self {
            by_name,
            names_by_uuid,
        })
    }

    fn for_plane(&self, td: &OmeTiffData) -> Option<&PathBuf> {
        let name = td
            .filename
            .as_deref()
            .or_else(|| self.names_by_uuid.get(td.uuid.as_deref()?).copied())?;
        self.by_name.get(name)?.as_ref()
    }
}

/// Compare two paths by canonicalised form when possible, falling back to a
/// component comparison.
fn paths_equal(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

/// Resolve a `<UUID FileName>` relative to `base_dir`, returning the path only if
/// it exists (mirrors Java `normalizeFilename` + existence check, with the
/// basename retry used for old absolute-path writers).
fn resolve_companion_path(base_dir: Option<&Path>, filename: &str) -> Option<PathBuf> {
    let trimmed = filename.trim();
    if trimmed.is_empty() {
        return None;
    }
    let filename_path = Path::new(trimmed);
    if filename_path.is_absolute() {
        if filename_path.exists() {
            return Some(filename_path.to_path_buf());
        }
        // Old writers stored absolute paths; retry with basename in base_dir.
        if let (Some(dir), Some(base)) = (base_dir, filename_path.file_name()) {
            let retry = dir.join(base);
            if retry.exists() {
                return Some(retry);
            }
        }
        return None;
    }
    match base_dir {
        Some(dir) => {
            let candidate = confined_join(dir, trimmed)?;
            if candidate.exists() {
                Some(candidate)
            } else {
                None
            }
        }
        None => {
            // No directory context: only accept a bare filename in the cwd.
            if filename_path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return None;
            }
            if filename_path.exists() {
                Some(filename_path.to_path_buf())
            } else {
                None
            }
        }
    }
}

/// Build both the local logical-plane -> IFD map and the logical-plane ->
/// companion-file map for one OME image. `companions[i]` describes where
/// `image.tiff_data[i]`'s pixels live (see `CompanionPaths`).
fn build_ome_plane_maps(
    image: &OmeTiffImage,
    physical_ifd_count: usize,
    companions: &[Option<&PathBuf>],
) -> Result<(Vec<Option<usize>>, Vec<Option<ExternalPlane>>)> {
    let plane_count = image
        .size_z
        .saturating_mul(image.effective_c)
        .saturating_mul(image.size_t) as usize;
    let mut map = checked_vec_with_capacity(plane_count, "OME local plane map")?;
    let mut external = if companions.iter().any(Option::is_some) {
        let mut slots = checked_vec_with_capacity(plane_count, "OME external plane map")?;
        slots.resize(plane_count, None);
        slots
    } else {
        Vec::new()
    };
    map.resize(plane_count, None);
    if plane_count == 0 {
        return Ok((map, external));
    }

    if image.tiff_data.is_empty() {
        for (plane, slot) in map.iter_mut().enumerate() {
            if plane < physical_ifd_count {
                *slot = Some(plane);
            }
        }
        return Ok((map, external));
    }

    let mut z_one_indexed: Option<bool> = None;
    let mut c_one_indexed: Option<bool> = None;
    let mut t_one_indexed: Option<bool> = None;
    for td in &image.tiff_data {
        if td.first_c >= image.effective_c && c_one_indexed.is_none() {
            c_one_indexed = Some(true);
        } else if td.first_c == 0 {
            c_one_indexed = Some(false);
        }
        if td.first_z >= image.size_z && z_one_indexed.is_none() {
            z_one_indexed = Some(true);
        } else if td.first_z == 0 {
            z_one_indexed = Some(false);
        }
        if td.first_t >= image.size_t && t_one_indexed.is_none() {
            t_one_indexed = Some(true);
        } else if td.first_t == 0 {
            t_one_indexed = Some(false);
        }
        if td.first_z == 0 && td.first_c == 0 && td.first_t == 0 {
            break;
        }
    }

    let logical_start = |td: &OmeTiffData| {
        let (z, c, t) =
            normalize_ome_tiff_coordinates(td, z_one_indexed, c_one_indexed, t_one_indexed);
        ome_plane_index(
            z,
            c,
            t,
            image.size_z,
            image.effective_c,
            image.size_t,
            image.dimension_order,
        )
    };
    // OMETiffReader fills an omitted PlaneCount up to the next previously
    // confirmed plane. Explicit ranges confirm every member, implicit ones
    // only their first. Future explicit records must not truncate an earlier
    // fill, since a later replacement need not cover its entire tail.
    let mut certain = image
        .tiff_data
        .iter()
        .any(|td| td.plane_count.is_none())
        .then(|| vec![false; plane_count]);
    let mut implicit_end = 0;
    for (i, td) in image.tiff_data.iter().enumerate() {
        let Some(start_logical) = logical_start(td) else {
            continue;
        };
        let companion = companions[i];
        let available = plane_count - start_logical;
        let limit = td.plane_count.unwrap_or(available).min(available);
        if let Some(certain) = &mut certain {
            if td.plane_count.is_some() {
                certain[start_logical..start_logical + limit].fill(true);
            } else if i >= implicit_end {
                // Consecutive implicit records can share one scan. Each new
                // start replaces the preceding fill through the next boundary.
                implicit_end = i;
                for next in image.tiff_data[i..]
                    .iter()
                    .take_while(|d| d.plane_count.is_none())
                {
                    if let Some(index) = logical_start(next) {
                        certain[index] = true;
                    }
                    implicit_end += 1;
                }
            }
        }
        // The logical index already follows DimensionOrder, so advancing
        // one plane increments the index in all six orders.
        for offset in 0..limit {
            let logical = start_logical + offset;
            if offset > 0
                && td.plane_count.is_none()
                && certain.as_ref().is_some_and(|c| c[logical])
            {
                break;
            }
            // Java replaces the entire plane binding when a later explicit
            // TiffData overlaps an earlier range. A stale companion would
            // otherwise take precedence even over a valid local directory.
            // checked_add keeps an overflowing IFD unbound on 32-bit hosts.
            let ifd = td.ifd.checked_add(offset);
            map[logical] = ifd.filter(|&n| companion.is_none() && n < physical_ifd_count);
            if let Some(slot) = external.get_mut(logical) {
                *slot = companion.zip(ifd).map(|(path, ifd)| ExternalPlane {
                    sub_offset: None,
                    path: path.clone(),
                    ifd,
                });
            }
        }
    }

    Ok((map, external))
}

fn normalize_ome_tiff_coordinates(
    td: &OmeTiffData,
    z_one_indexed: Option<bool>,
    c_one_indexed: Option<bool>,
    t_one_indexed: Option<bool>,
) -> (u32, u32, u32) {
    let mut z = td.first_z;
    let mut c = td.first_c;
    let mut t = td.first_t;
    if z_one_indexed == Some(true) && z > 0 {
        z -= 1;
    }
    if c_one_indexed == Some(true) && c > 0 {
        c -= 1;
    }
    if t_one_indexed == Some(true) && t > 0 {
        t -= 1;
    }
    (z, c, t)
}

fn xml_attr(tag_text: &str, attr: &str) -> Option<String> {
    let bytes = tag_text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !is_xml_name_start(bytes[i]) {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && is_xml_name_char(bytes[i]) {
            i += 1;
        }
        if name_start == i {
            break;
        }
        let name = &tag_text[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            continue;
        }
        let quote = bytes[i];
        let value_start = i + 1;
        i = value_start;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if local_xml_name(name).eq_ignore_ascii_case(attr) {
            return Some(crate::common::xml::decode_xml_escaped_str(
                &tag_text[value_start..i],
            ));
        }
        i += usize::from(i < bytes.len());
    }
    None
}

fn parse_u32_attr(tag_text: &str, attr: &str) -> Option<u32> {
    xml_attr(tag_text, attr).and_then(|s| s.parse().ok())
}

fn start_tag_at(xml: &str, pos: usize) -> &str {
    let tail = &xml[pos..];
    let end = xml_tag_end(tail, 0).unwrap_or(tail.len());
    &tail[..end]
}

#[derive(Debug, Clone, Copy)]
struct XmlTag<'a> {
    start: usize,
    end: usize,
    name: &'a str,
    closing: bool,
    self_closing: bool,
}

fn start_tag_positions(xml: &str, local_name: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut search_from = 0;
    while let Some(tag) = next_xml_tag(xml, search_from) {
        if !tag.closing && local_xml_name(tag.name).eq_ignore_ascii_case(local_name) {
            out.push(tag.start);
        }
        search_from = tag.end;
    }
    out
}

fn is_ome_xml_description(xml: &str) -> bool {
    !start_tag_positions(xml.trim_start(), "OME").is_empty()
}

fn ome_root_uuid(xml: &str) -> Option<String> {
    let trimmed = xml.trim_start();
    start_tag_positions(trimmed, "OME")
        .into_iter()
        .next()
        .map(|pos| start_tag_at(trimmed, pos))
        .and_then(|tag| xml_attr(tag, "UUID"))
        .filter(|s| !s.trim().is_empty())
}

/// Java `XMLTools.sanitizeXML`: ISO control characters other than LF, TAB
/// and CR (and undefined characters) become spaces; `&#` loses its `&`.
fn sanitize_xml(s: &str) -> String {
    let mut c: Vec<char> = s.chars().collect();
    for i in 0..c.len() {
        if (c[i].is_control() && c[i] != '\n' && c[i] != '\t' && c[i] != '\r')
            || c[i] == '\u{FFFE}'
            || c[i] == '\u{FFFF}'
        {
            c[i] = ' ';
        }
        // eliminate invalid &# sequences
        if i > 0 && c[i - 1] == '&' && c[i] == '#' {
            c[i - 1] = ' ';
        }
    }
    c.into_iter().collect()
}

/// Java `XMLTools.parseXML(String)` with its `MetadataHandler`: an element
/// without attributes extends the current key with " - name" (the key starts
/// as "null"), one with attributes resets it to its name and stores
/// "name - attr" for each attribute; every character chunk is stored under
/// the current key (later chunks overwrite). `None` when parsing fails.
fn parse_xml_metadata(xml: &str) -> Option<HashMap<String, String>> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_str(xml);
    let mut metadata = HashMap::new();
    let mut current_qname = "null".to_string();
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) | Event::Empty(element) => {
                let q_name = String::from_utf8_lossy(element.name().as_ref()).into_owned();
                let attributes: Vec<_> = element
                    .attributes()
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .ok()?;
                if attributes.is_empty() {
                    current_qname = format!("{current_qname} - {q_name}");
                } else {
                    current_qname = q_name.clone();
                }
                for attribute in attributes {
                    let name = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
                    let value = crate::common::xml::decode_xml_attr(attribute, reader.decoder())?;
                    metadata.insert(format!("{q_name} - {name}"), value);
                }
            }
            Event::Text(text) => {
                metadata.insert(current_qname.clone(), text.decode().ok()?.into_owned());
            }
            Event::CData(text) => {
                metadata.insert(current_qname.clone(), text.decode().ok()?.into_owned());
            }
            Event::GeneralRef(reference) => {
                metadata.insert(
                    current_qname.clone(),
                    crate::common::xml::decode_xml_ref(&reference)?,
                );
            }
            // Xerces rejects an XML declaration after the <root> wrapper.
            Event::Decl(_) => return None,
            Event::Eof => break,
            _ => {}
        }
    }
    Some(metadata)
}

/// Java TiffReader.checkCommentImageJ: an ImageDescription comment is ImageJ-style
/// if it begins with `ImageJ=`.
fn check_comment_imagej(comment: &str) -> bool {
    comment.starts_with("ImageJ=")
}

/// Mirror of Java TiffReader.parseCommentImageJ + populateMetadataStoreImageJ,
/// restricted to the *metadata* it produces (no dimension/order changes). Parses
/// the ImageJ newline-delimited key=value comment and records the standard fields
/// Java's BaseTiffReader/TiffReader surface:
///   - `description`        (the comment, newlines joined with "; " as in
///     initMetadataStore -> setImageDescription)
///   - `Unit`               (calibrationUnit, from `unit=`)
///   - `Spacing` / PhysicalSizeZ      (from `spacing=`)
///   - `Frame Interval` / TimeIncrement (seconds, from `finterval=`)
///   - `X Origin` / `Y Origin`        (plane stage origin, from `xorigin=`/`yorigin=`)
///   - `Color mode`         (from `mode=`)
///     plus any other `key=value` token as an original-metadata entry.
///
/// Java keys are preserved verbatim so downstream consumers match the reference.
/// Dimension sizes (channels/slices/frames/images) are intentionally NOT applied:
/// this port keeps the existing TIFF dimension/series logic unchanged.
fn parse_comment_imagej(
    comment: &str,
    out: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) {
    use crate::common::metadata::MetadataValue;

    // put("ImageJ", first line after the "ImageJ=" prefix)
    let after_prefix = &comment[7..];
    let imagej_value = match after_prefix.find('\n') {
        Some(nl) => &after_prefix[..nl],
        None => after_prefix,
    };
    out.insert(
        "ImageJ".into(),
        MetadataValue::String(imagej_value.to_string()),
    );

    let mut physical_size_z: Option<f64> = None;
    let mut time_increment: Option<f64> = None;

    for token in comment.split('\n') {
        let eq = token.find('=');
        let value = eq.map(|i| &token[i + 1..]);

        // channels= / slices= / frames= / images= set the ZCT sizes only
        if token.starts_with("channels=")
            || token.starts_with("slices=")
            || token.starts_with("frames=")
            || token.starts_with("images=")
        {
        } else if let Some(value) = token.strip_prefix("mode=") {
            out.insert(
                "Color mode".into(),
                MetadataValue::String(value.to_string()),
            );
        } else if let Some(value) = token.strip_prefix("unit=") {
            out.insert("Unit".into(), MetadataValue::String(value.to_string()));
        } else if let Some(value) = token.strip_prefix("finterval=") {
            if let Ok(v) = value.trim().parse::<f64>() {
                time_increment = Some(v);
                // Java stores a Time(seconds) object; surface the numeric value.
                out.insert("Frame Interval".into(), MetadataValue::Float(v));
            }
        } else if let Some(value) = token.strip_prefix("spacing=") {
            if let Ok(v) = value.trim().parse::<f64>() {
                physical_size_z = Some(v);
                out.insert("Spacing".into(), MetadataValue::Float(v));
            }
        } else if let Some(value) = token.strip_prefix("xorigin=") {
            if let Ok(v) = value.trim().parse::<i64>() {
                out.insert("X Origin".into(), MetadataValue::Int(v));
            }
        } else if let Some(value) = token.strip_prefix("yorigin=") {
            if let Ok(v) = value.trim().parse::<i64>() {
                out.insert("Y Origin".into(), MetadataValue::Int(v));
            }
        } else if let (Some(eq), Some(value)) = (eq, value) {
            if eq > 0 {
                let key = token[..eq].trim();
                if !key.is_empty() {
                    out.insert(key.to_string(), MetadataValue::String(value.to_string()));
                }
            }
        }
    }

    // populateMetadataStoreImageJ: PhysicalSizeZ uses the absolute value; Java
    // stores it on Pixels. We surface it under the OME-style key as well so it is
    // discoverable alongside the original "Spacing" entry.
    if let Some(z) = physical_size_z {
        let z = z.abs();
        out.insert("PhysicalSizeZ".into(), MetadataValue::Float(z));
    }
    if let Some(t) = time_increment {
        out.insert("TimeIncrement".into(), MetadataValue::Float(t));
    }

    // parseCommentImageJ: `description = ""` (initMetadataStore then stores
    // that empty description, verified against the Java oracle).
    out.insert("description".into(), MetadataValue::String(String::new()));
}

/// Java `TiffReader.parseCommentMetamorph`: `key:value` lines become
/// metadata; the last line without a colon is the description.
fn parse_comment_metamorph(
    comment: &str,
    out: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) -> Option<String> {
    let mut description = None;
    for line in comment.split('\n').filter(|line| !line.is_empty()) {
        let Some(colon) = line.find(':') else {
            put_comment_meta(out, "Comment", line);
            description = Some(line.to_string());
            continue;
        };
        put_comment_meta(out, &line[..colon], &line[colon + 1..]);
    }
    description
}

/// Java `TiffReader.parseCommentGeneric`: for multi-line comments,
/// `key=value` lines become metadata and the remaining non-`[` lines form
/// the description.
fn parse_comment_generic(
    comment: &str,
    out: &mut HashMap<String, crate::common::metadata::MetadataValue>,
) -> Option<String> {
    // Java String.split drops trailing empty strings.
    let lines: Vec<&str> = comment.trim_end_matches('\n').split('\n').collect();
    if lines.len() <= 1 {
        return None;
    }
    let mut buf = String::with_capacity(comment.len());
    for line in lines {
        if let Some(eq) = line.find('=') {
            put_comment_meta(out, line[..eq].trim(), line[eq + 1..].trim());
        } else if !line.starts_with('[') {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    put_comment_meta(out, "Comment", &buf);
    Some(buf)
}

/// Java `addGlobalMeta(key, value)` for comment-derived values. Rust keeps
/// global and reader-internal keys (PhysicalSizeX, ImageDescription, ...)
/// in one map, so comment text never overwrites an existing key.
fn put_comment_meta(
    out: &mut HashMap<String, crate::common::metadata::MetadataValue>,
    key: &str,
    value: &str,
) {
    out.entry(key.to_string())
        .or_insert_with(|| crate::common::metadata::MetadataValue::String(value.to_string()));
}

fn apply_imagej_dimensions(comment: &str, meta: &mut ImageMetadata) {
    let value = |key: &str| -> Option<u32> {
        let prefix = format!("{key}=");
        comment.split('\n').find_map(|token| {
            token
                .strip_prefix(&prefix)
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|&v| v > 0)
        })
    };

    let declared_images = value("images").unwrap_or(meta.image_count);
    if declared_images != meta.image_count {
        return;
    }

    let z = value("slices").unwrap_or(1);
    let logical_c = value("channels").unwrap_or(1);
    let t = value("frames").unwrap_or(1);
    if z.saturating_mul(logical_c).saturating_mul(t) != meta.image_count {
        return;
    }

    let samples = if meta.is_rgb { meta.size_c.max(1) } else { 1 };
    meta.size_z = z;
    meta.size_c = logical_c.saturating_mul(samples);
    meta.size_t = t;
    meta.dimension_order = DimensionOrder::XYCZT;
}

/// True if `path` ends with the OME companion-metadata suffix `companion.ome`
/// (Java OMETiffReader.checkSuffix). Case-insensitive.
fn has_companion_ome_suffix(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase().ends_with("companion.ome"))
        .unwrap_or(false)
}

/// Extract the `MetadataFile` reference of a binary-only OME-TIFF. The OME-XML of
/// a binary-only file is just `<OME><BinaryOnly UUID="..." MetadataFile="..."/></OME>`
/// (Java BinaryOnly / meta.getBinaryOnlyMetadataFile). Returns the referenced
/// filename when present.
fn binary_only_metadata_file(xml: &str) -> Option<String> {
    start_tag_positions(xml, "BinaryOnly")
        .first()
        .map(|&pos| start_tag_at(xml, pos))
        .and_then(|tag| xml_attr(tag, "MetadataFile"))
        .filter(|s| !s.trim().is_empty())
}

/// Read the OME-XML from a companion metadata file. Mirrors Java
/// `OMETiffReader.readMetadataFile`: when the metadata file is itself an OME-TIFF
/// the XML lives in the first IFD's ImageDescription; a plain `.ome` (XML) file
/// is read directly.
fn read_metadata_companion(path: &Path) -> Result<String> {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_ascii_lowercase())
        .unwrap_or_default();
    let is_tiff = lower.ends_with("ome.tiff")
        || lower.ends_with("ome.tif")
        || lower.ends_with("ome.tf2")
        || lower.ends_with("ome.tf8")
        || lower.ends_with("ome.btf");
    if is_tiff {
        let f = File::open(path).map_err(BioFormatsError::Io)?;
        let mut parser = TiffParser::new(BufReader::new(f))?;
        let ifds = parser.read_ifds()?;
        let first = ifds
            .first()
            .ok_or_else(|| BioFormatsError::Format("metadata OME-TIFF has no IFDs".into()))?;
        first
            .get_str(tag::IMAGE_DESCRIPTION)
            .map(str::to_owned)
            .ok_or_else(|| {
                BioFormatsError::Format("metadata OME-TIFF has no ImageDescription".into())
            })
    } else {
        crate::common::io::read_to_string(path).map_err(BioFormatsError::Io)
    }
}

fn matching_end_tag_start(xml: &str, open_pos: usize, local_name: &str) -> Option<usize> {
    let open = parse_xml_tag_at(xml, open_pos)?;
    if open.self_closing {
        return Some(open.end);
    }

    let mut depth = 1usize;
    let mut search_from = open.end;
    while let Some(tag) = next_xml_tag(xml, search_from) {
        if local_xml_name(tag.name).eq_ignore_ascii_case(local_name) {
            if tag.closing {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(tag.start);
                }
            } else if !tag.self_closing {
                depth += 1;
            }
        }
        search_from = tag.end;
    }
    None
}

fn next_xml_tag<'a>(xml: &'a str, from: usize) -> Option<XmlTag<'a>> {
    let mut search_from = from;
    while let Some(rel) = xml.get(search_from..)?.find('<') {
        let pos = search_from + rel;
        // Literal markup inside a description or commented-out TiffData
        // must never be treated as a physical file or plane reference.
        let rest = &xml[pos..];
        let terminator = if rest.starts_with("<!--") {
            Some("-->")
        } else if rest.starts_with("<![CDATA[") {
            Some("]]>")
        } else if rest.starts_with("<?") {
            Some("?>")
        } else {
            None
        };
        if let Some(end) = terminator {
            search_from = pos + rest.find(end)? + end.len();
            continue;
        }
        if let Some(tag) = parse_xml_tag_at(xml, pos) {
            return Some(tag);
        }
        search_from = pos + 1;
    }
    None
}

fn parse_xml_tag_at<'a>(xml: &'a str, pos: usize) -> Option<XmlTag<'a>> {
    let bytes = xml.as_bytes();
    if bytes.get(pos).copied()? != b'<' {
        return None;
    }

    let mut i = pos + 1;
    let closing = bytes.get(i).copied() == Some(b'/');
    if closing {
        i += 1;
    }
    if matches!(bytes.get(i).copied(), Some(b'!' | b'?')) {
        return None;
    }
    if !bytes.get(i).copied().is_some_and(is_xml_name_start) {
        return None;
    }

    let name_start = i;
    while bytes.get(i).copied().is_some_and(is_xml_name_char) {
        i += 1;
    }
    let end = xml_tag_end(xml, pos)?;
    let before_close = xml[pos..end - 1].trim_end();
    Some(XmlTag {
        start: pos,
        end,
        name: &xml[name_start..i],
        closing,
        self_closing: !closing && before_close.ends_with('/'),
    })
}

fn xml_tag_end(xml: &str, pos: usize) -> Option<usize> {
    let mut quote = None;
    for (rel, ch) in xml.get(pos..)?.char_indices().skip(1) {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            (None, '>') => return Some(pos + rel + ch.len_utf8()),
            _ => {}
        }
    }
    None
}

fn local_xml_name(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn is_xml_name_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b':'
}

fn is_xml_name_char(byte: u8) -> bool {
    is_xml_name_start(byte) || byte.is_ascii_digit() || byte == b'-' || byte == b'.'
}

fn parse_dimension_order(value: &str) -> DimensionOrder {
    match value {
        "XYZCT" => DimensionOrder::XYZCT,
        "XYZTC" => DimensionOrder::XYZTC,
        "XYCTZ" => DimensionOrder::XYCTZ,
        "XYTCZ" => DimensionOrder::XYTCZ,
        "XYTZC" => DimensionOrder::XYTZC,
        _ => DimensionOrder::XYCZT,
    }
}

fn parse_ome_pixel_type(value: &str) -> (PixelType, u8) {
    match value.to_ascii_lowercase().as_str() {
        "bit" => (PixelType::Bit, 1),
        "int8" => (PixelType::Int8, 8),
        "uint8" => (PixelType::Uint8, 8),
        "int16" => (PixelType::Int16, 16),
        "uint16" => (PixelType::Uint16, 16),
        "int32" => (PixelType::Int32, 32),
        "uint32" => (PixelType::Uint32, 32),
        "float" | "float32" => (PixelType::Float32, 32),
        "double" | "float64" => (PixelType::Float64, 64),
        _ => (PixelType::Uint8, 8),
    }
}

pub(super) fn ome_plane_index(
    z: u32,
    c: u32,
    t: u32,
    size_z: u32,
    size_c: u32,
    size_t: u32,
    order: DimensionOrder,
) -> Option<usize> {
    if z >= size_z || c >= size_c || t >= size_t {
        return None;
    }
    Some(match order {
        DimensionOrder::XYZCT => t * size_z * size_c + c * size_z + z,
        DimensionOrder::XYZTC => c * size_z * size_t + t * size_z + z,
        DimensionOrder::XYCZT => t * size_c * size_z + z * size_c + c,
        DimensionOrder::XYCTZ => z * size_c * size_t + t * size_c + c,
        DimensionOrder::XYTCZ => z * size_t * size_c + c * size_t + t,
        DimensionOrder::XYTZC => c * size_t * size_z + z * size_t + t,
    } as usize)
}

// A compressed tile needs full decompression, but only the overlap with
// the requested window needs expansion and photometric conversion. Use
// the same offsets for chunky tiles and for each separate color plane.
// `windowed`: `tile` holds only the overlap rectangle (byte-aligned
// samples), as decoded for a JPEG 2000 tile window.
fn copy_tile_overlap(
    info: &IfdInfo,
    tile: &[u8],
    samples: u32,
    le: bool,
    (tx, ty): (u32, u32),
    (x, y, w, h): (u32, u32, u32, u32),
    windowed: bool,
    out: &mut [u8],
) -> Result<()> {
    let (sx, sy) = (x.saturating_sub(tx), y.saturating_sub(ty));
    let (dx, dy) = (tx.saturating_sub(x), ty.saturating_sub(y));
    let width = (info.tile_width - sx).min(w - dx);
    let height = (info.tile_height - sy).min(h - dy);
    let bytes = usize::from(info.decoded_bits().div_ceil(8)) * samples as usize;
    let stride = checked_packed_row_bytes(info.tile_width, samples, info.decoded_bits())?;
    let row_len = width as usize * bytes;
    let expanded;
    let (source, step) = if windowed {
        (tile, row_len)
    } else if info.decoded_bits() % 8 != 0 {
        let source = &tile[sy as usize * stride..];
        expanded = unpack_bytes_packed(
            source,
            info.tile_width,
            height,
            samples,
            info.decoded_bits(),
            le,
            sx..sx + width,
        )?;
        (expanded.as_slice(), row_len)
    } else {
        (&tile[sy as usize * stride + sx as usize * bytes..], stride)
    };
    for row in 0..height as usize {
        let start = ((dy as usize + row) * w as usize + dx as usize) * bytes;
        let dst = &mut out[start..start + row_len];
        dst.copy_from_slice(&source[row * step..row * step + row_len]);
        apply_photometric(dst, info, le);
    }
    Ok(())
}

fn checked_mul_usize(a: usize, b: usize, context: &str) -> Result<usize> {
    a.checked_mul(b)
        .ok_or_else(|| BioFormatsError::Format(format!("{context} overflows usize")))
}

fn checked_vec_with_capacity<T>(capacity: usize, context: &str) -> Result<Vec<T>> {
    const MAX_TIFF_BUFFER_BYTES: usize = 1 << 31;
    if capacity.saturating_mul(std::mem::size_of::<T>()) > MAX_TIFF_BUFFER_BYTES {
        return Err(BioFormatsError::Format(format!(
            "{context} is too large to allocate"
        )));
    }
    let mut out = Vec::new();
    out.try_reserve_exact(capacity)
        .map_err(|_| BioFormatsError::Format(format!("{context} allocation failed")))?;
    Ok(out)
}

fn checked_row_bytes(width: u32, samples_per_pixel: u32, bytes_per_sample: u32) -> Result<usize> {
    checked_mul_usize(
        width as usize,
        samples_per_pixel as usize,
        "TIFF row samples",
    )
    .and_then(|v| checked_mul_usize(v, bytes_per_sample as usize, "TIFF row bytes"))
}

fn checked_packed_row_bytes(
    width: u32,
    samples_per_pixel: u32,
    bits_per_sample: u16,
) -> Result<usize> {
    let bits = checked_mul_usize(
        width as usize,
        samples_per_pixel as usize,
        "TIFF row samples",
    )
    .and_then(|v| checked_mul_usize(v, bits_per_sample as usize, "TIFF packed row bits"))?;
    bits.checked_add(7)
        .map(|v| v / 8)
        .ok_or_else(|| BioFormatsError::Format("TIFF packed row bytes overflow".into()))
}

// The validated window is half-open. Start at its first strip even
// when a file contains hundreds of thousands of single-row strips.
fn strip_window(y: u32, end: u32, rows: u32, count: usize) -> std::ops::Range<usize> {
    (y / rows) as usize..(end.div_ceil(rows) as usize).min(count)
}

fn checked_strip_start_row(strip_idx: usize, rows_per_strip: u32) -> Result<u32> {
    let row = (strip_idx as u64)
        .checked_mul(rows_per_strip as u64)
        .ok_or_else(|| BioFormatsError::Format("TIFF strip row offset overflows".into()))?;
    u32::try_from(row)
        .map_err(|_| BioFormatsError::Format("TIFF strip row offset overflows u32".into()))
}

/// Decode only the requested columns, retaining TIFF's MSB-first bit
/// order and byte-aligned row padding. A sample may span multiple bytes.
fn unpack_bytes_packed(
    data: &[u8],
    width: u32,
    height: u32,
    samples_per_pixel: u32,
    bits_per_sample: u16,
    little_endian: bool,
    columns: std::ops::Range<u32>,
) -> Result<Vec<u8>> {
    let row_bytes = checked_packed_row_bytes(width, samples_per_pixel, bits_per_sample)?;
    let first = columns.start as usize * samples_per_pixel as usize;
    let end = columns.end as usize * samples_per_pixel as usize;
    let bits = bits_per_sample as usize;
    let bytes = bits.div_ceil(8);
    let output_row = checked_mul_usize(end - first, bytes, "TIFF expanded row")?;
    let len = checked_mul_usize(output_row, height as usize, "TIFF expanded samples")?;
    let mut out = checked_vec_with_capacity(len, "TIFF expanded samples")?;
    let mask = (1u64 << bits) - 1;
    for row in 0..height as usize {
        let start = row * row_bytes;
        let Some(src) = data.get(start..start + row_bytes) else {
            // Some Nikon decoders return a short strip. Preserve blank rows.
            out.resize(out.len() + output_row, 0);
            continue;
        };
        if matches!(bits, 1 | 2 | 4) {
            for sample in first..end {
                let bit = sample * bits;
                out.push((src[bit / 8] >> (8 - bits - bit % 8)) & mask as u8);
            }
        } else {
            for sample in first..end {
                let bit = sample * bits;
                let next = bit + bits;
                let mut word = 0u64;
                for &byte in &src[bit / 8..next.div_ceil(8)] {
                    word = (word << 8) | u64::from(byte);
                }
                let value = (word >> ((8 - next % 8) % 8)) & mask;
                if bytes == 1 {
                    out.push(value as u8);
                } else if little_endian {
                    out.extend_from_slice(&value.to_le_bytes()[..bytes]);
                } else {
                    out.extend_from_slice(&value.to_be_bytes()[8 - bytes..]);
                }
            }
        }
    }
    Ok(out)
}

fn crop_unpacked_rows(
    data: &[u8],
    full_width: u32,
    samples_per_pixel: u32,
    x: u32,
    w: u32,
    h: u32,
) -> Vec<u8> {
    if x == 0 && w == full_width {
        return data.to_vec();
    }

    let full_row = full_width as usize * samples_per_pixel as usize;
    let x_start = x as usize * samples_per_pixel as usize;
    let x_len = w as usize * samples_per_pixel as usize;
    let mut out = Vec::with_capacity(h as usize * x_len);
    for row in 0..h as usize {
        let start = row * full_row + x_start;
        let end = start + x_len;
        if end <= data.len() {
            out.extend_from_slice(&data[start..end]);
        }
    }
    out
}

fn apply_photometric(data: &mut [u8], info: &IfdInfo, little_endian: bool) {
    let photometric = info.photometric;
    // Invert signed codec output through the sign extension. For unsigned
    // samples the maximum still comes from the declared precision.
    let bits_per_sample = info.sample_precision();
    if photometric != Photometric::MinIsWhite && photometric != Photometric::Cmyk {
        return;
    }

    // Sub-byte depths (1/2/4 bits) arrive as one unpacked sample per byte; invert
    // against the sub-byte maximum directly.
    if bits_per_sample < 8 {
        let max = ((1u16 << bits_per_sample) - 1) as u8;
        for b in data {
            *b = max.saturating_sub(*b);
        }
        return;
    }

    // Byte-aligned and packed (>=8 bit) samples are stored as `bytes_per_sample`
    // little/big-endian bytes by the unpacking code. Mirror Java TiffParser's
    // `value = maxValue - value` with `maxValue = 2^bps - 1` over that stride, so
    // 12-bit, 32-bit, etc. WhiteIsZero/CMYK images are inverted instead of being
    // silently passed through.
    let bytes_per_sample = usize::from(info.decoded_bits().div_ceil(8));
    if bytes_per_sample == 0 {
        return;
    }
    // 2^bps - 1 (saturates at u64::MAX for bps >= 64, which never inverts below).
    let max: u64 = if bits_per_sample >= 64 {
        u64::MAX
    } else {
        (1u64 << bits_per_sample) - 1
    };
    for px in data.chunks_exact_mut(bytes_per_sample) {
        let mut value: u64 = 0;
        for b in 0..bytes_per_sample {
            let byte = px[b] as u64;
            if little_endian {
                value |= byte << (8 * b);
            } else {
                value |= byte << (8 * (bytes_per_sample - 1 - b));
            }
        }
        let inverted = max.wrapping_sub(value) & max;
        for b in 0..bytes_per_sample {
            let shift = if little_endian {
                8 * b
            } else {
                8 * (bytes_per_sample - 1 - b)
            };
            px[b] = ((inverted >> shift) & 0xff) as u8;
        }
    }
}

/// True when a YCbCr IFD is codec-compressed to RGB bytes (old/new-style JPEG
/// or JPEG-XR). These IFDs are decoded through the generic RGB path rather than
/// the manual TIFF YCbCr (tag 529/532) conversion.
fn ycbcr_decoded_by_jpeg(info: &IfdInfo) -> bool {
    info.photometric == Photometric::YCbCr
        && matches!(
            info.compression,
            Compression::Jpeg | Compression::JpegNew | Compression::JpegXR
        )
}

/// Decide how a JPEG-compressed strip/tile's components map to output channels.
///
/// Java reads Aperio/Leica TIFF JPEG tiles whose `PhotometricInterpretation` is
/// RGB (2) WITHOUT applying the YCbCr→RGB transform (ImageIO emits the stored
/// components as-is); libjpeg would otherwise assume YCbCr and
/// corrupt the pixels. YCbCr-photometric JPEGs keep the default conversion.
// TiffParser.getTile: `codecOptions.ycbcr = photometric == Y_CB_CR && ...`.
fn jpeg_color_for(info: &IfdInfo) -> JpegColor {
    if info.photometric == Photometric::YCbCr {
        JpegColor::YCbCr
    } else {
        JpegColor::Default
    }
}

fn tiff_lossy_codec(info: &IfdInfo) -> Option<LossyCodec> {
    match info.compression {
        Compression::Jpeg | Compression::JpegNew => Some(LossyCodec::Jpeg {
            color_space: match info.photometric {
                Photometric::Rgb => JpegColorSpace::Rgb,
                Photometric::YCbCr => JpegColorSpace::YCbCr,
                Photometric::MinIsBlack | Photometric::MinIsWhite => JpegColorSpace::Gray,
                _ => JpegColorSpace::Unknown,
            },
            subsampling: if info.photometric == Photometric::YCbCr {
                Some(match info.ycbcr_subsampling {
                    (1, 1) => JpegSubsampling::Cs444,
                    (2, 1) => JpegSubsampling::Cs422,
                    (2, 2) => JpegSubsampling::Cs420,
                    (horizontal, vertical) => JpegSubsampling::Other {
                        horizontal,
                        vertical,
                    },
                })
            } else {
                None
            },
        }),
        Compression::Jpeg2000 => Some(LossyCodec::Jpeg2000 {
            container: Jpeg2000Container::Unknown,
        }),
        Compression::JpegXR => Some(LossyCodec::JpegXr),
        _ => None,
    }
}

fn tiff_compressed_modes(info: &IfdInfo) -> Vec<CompressedTileMode> {
    // Each separate sample has its own block. The single-stream extraction
    // below would silently return just the first channel as a complete tile.
    if info.planar_config == 2 && info.samples_per_pixel > 1 {
        return Vec::new();
    }
    match info.compression {
        Compression::Jpeg | Compression::JpegNew if info.jpeg_tables.is_some() => {
            vec![CompressedTileMode::DerivedLosslessJpeg]
        }
        Compression::Jpeg | Compression::JpegNew | Compression::Jpeg2000 | Compression::JpegXR => {
            vec![CompressedTileMode::OriginalBytes]
        }
        _ => Vec::new(),
    }
}

fn tiff_compressed_grid(info: &IfdInfo) -> Result<(u32, u32, u64, u64)> {
    if info.is_tiled {
        if info.tile_width == 0 || info.tile_height == 0 {
            return Err(BioFormatsError::Format(
                "TIFF compressed tile dimensions are zero".into(),
            ));
        }
        Ok((
            info.tile_width,
            info.tile_height,
            u64::from(info.width).div_ceil(u64::from(info.tile_width)),
            u64::from(info.height).div_ceil(u64::from(info.tile_height)),
        ))
    } else {
        // Writers may pad offset arrays. Match the physical image grid,
        // including a single strip declared with RowsPerStrip = u32::MAX.
        let rows_per_strip = info.rows_per_strip.max(1).min(info.height);
        let rows = u64::from(info.height).div_ceil(u64::from(rows_per_strip));
        Ok((info.width, rows_per_strip, 1, rows))
    }
}

#[allow(clippy::type_complexity)]
fn tiff_compressed_block(
    info: &IfdInfo,
    col: u64,
    row: u64,
) -> Result<(u64, u64, u64, u64, u32, u32, u32, u32)> {
    let (tile_width, tile_height, tiles_across, tiles_down) = tiff_compressed_grid(info)?;
    if col >= tiles_across || row >= tiles_down {
        return Err(BioFormatsError::Format(format!(
            "TIFF compressed block ({col}, {row}) out of range ({tiles_across}x{tiles_down})"
        )));
    }
    let index = if info.is_tiled {
        row.checked_mul(tiles_across)
            .and_then(|base| base.checked_add(col))
            .ok_or_else(|| BioFormatsError::Format("TIFF compressed tile index overflows".into()))?
            as usize
    } else {
        if col != 0 {
            return Err(BioFormatsError::Format(
                "TIFF stripped compressed blocks only have column 0".into(),
            ));
        }
        row as usize
    };
    let (offsets, byte_counts) = if info.is_tiled {
        (&info.tile_offsets, &info.tile_byte_counts)
    } else {
        (&info.strip_offsets, &info.strip_byte_counts)
    };
    let offset = *offsets.get(index).ok_or_else(|| {
        BioFormatsError::Format(format!("TIFF compressed block {index} has no offset"))
    })?;
    let length = *byte_counts.get(index).ok_or_else(|| {
        BioFormatsError::Format(format!("TIFF compressed block {index} has no byte count"))
    })?;
    let origin_x = col * u64::from(tile_width);
    let origin_y = row * u64::from(tile_height);
    let width = u64::from(tile_width).min(u64::from(info.width).saturating_sub(origin_x)) as u32;
    let height = u64::from(tile_height).min(u64::from(info.height).saturating_sub(origin_y)) as u32;
    Ok((
        offset,
        length,
        origin_x,
        origin_y,
        width,
        height,
        tile_width,
        tile_height,
    ))
}

fn is_unsupported_ycbcr(info: &IfdInfo) -> bool {
    info.bits_per_sample != 8 || info.planar_config != 1 || info.samples_per_pixel < 3
}

fn ycbcr_strip_bytes(width: u32, rows: u32, subsampling: (u16, u16)) -> usize {
    let h = subsampling.0.max(1) as u32;
    let v = subsampling.1.max(1) as u32;
    let blocks_x = (width + h - 1) / h;
    let blocks_y = (rows + v - 1) / v;
    (blocks_x * blocks_y * (h * v + 2)) as usize
}

fn checked_ycbcr_strip_bytes(width: u32, rows: u32, subsampling: (u16, u16)) -> Result<usize> {
    let h = subsampling.0.max(1) as u64;
    let v = subsampling.1.max(1) as u64;
    let blocks_x = (width as u64)
        .checked_add(h - 1)
        .ok_or_else(|| BioFormatsError::Format("TIFF YCbCr block width overflows".into()))?
        / h;
    let blocks_y = (rows as u64)
        .checked_add(v - 1)
        .ok_or_else(|| BioFormatsError::Format("TIFF YCbCr block height overflows".into()))?
        / v;
    let samples_per_block = h
        .checked_mul(v)
        .and_then(|value| value.checked_add(2))
        .ok_or_else(|| BioFormatsError::Format("TIFF YCbCr block size overflows".into()))?;
    let bytes = blocks_x
        .checked_mul(blocks_y)
        .and_then(|value| value.checked_mul(samples_per_block))
        .ok_or_else(|| BioFormatsError::Format("TIFF YCbCr strip bytes overflow".into()))?;
    usize::try_from(bytes)
        .map_err(|_| BioFormatsError::Format("TIFF YCbCr strip bytes overflow usize".into()))
}

fn decode_ycbcr_chunky(
    data: &[u8],
    width: u32,
    height: u32,
    subsampling: (u16, u16),
    coefficients: (f32, f32, f32),
    reference_black_white: Option<[f32; 6]>,
) -> Result<Vec<u8>> {
    let hsub = subsampling.0.max(1) as u32;
    let vsub = subsampling.1.max(1) as u32;
    let plane_len = checked_mul_usize(width as usize, height as usize, "TIFF YCbCr plane length")?;
    let mut r = vec![0u8; plane_len];
    let mut g = vec![0u8; plane_len];
    let mut b = vec![0u8; plane_len];
    let mut offset = 0usize;

    for block_y in (0..height).step_by(vsub as usize) {
        for block_x in (0..width).step_by(hsub as usize) {
            let y_count = (hsub * vsub) as usize;
            if offset + y_count + 2 > data.len() {
                return Err(BioFormatsError::Format(
                    "TIFF YCbCr block is shorter than expected".into(),
                ));
            }
            let y_values = &data[offset..offset + y_count];
            let cb = data[offset + y_count] as f32;
            let cr = data[offset + y_count + 1] as f32;
            offset += y_count + 2;

            for yy in 0..vsub {
                for xx in 0..hsub {
                    let x = block_x + xx;
                    let y = block_y + yy;
                    if x >= width || y >= height {
                        continue;
                    }
                    let y_sample = y_values[(yy * hsub + xx) as usize] as f32;
                    let (rr, gg, bb) =
                        ycbcr_to_rgb(y_sample, cb, cr, coefficients, reference_black_white);
                    let idx = (y * width + x) as usize;
                    r[idx] = rr;
                    g[idx] = gg;
                    b[idx] = bb;
                }
            }
        }
    }

    let mut out = Vec::with_capacity((width * height * 3) as usize);
    out.extend_from_slice(&r);
    out.extend_from_slice(&g);
    out.extend_from_slice(&b);
    Ok(out)
}

fn ycbcr_to_rgb(
    y: f32,
    cb: f32,
    cr: f32,
    coefficients: (f32, f32, f32),
    reference_black_white: Option<[f32; 6]>,
) -> (u8, u8, u8) {
    let (luma_red, luma_green, luma_blue) = coefficients;
    let (y, cb, cr) = if let Some(rbw) = reference_black_white {
        (y - rbw[0], cb - rbw[2], cr - rbw[4])
    } else {
        (y, cb - 128.0, cr - 128.0)
    };
    let red = y + cr * (2.0 - 2.0 * luma_red);
    let blue = y + cb * (2.0 - 2.0 * luma_blue);
    let green = (y - luma_blue * blue - luma_red * red) / luma_green;
    (clamp_u8(red), clamp_u8(green), clamp_u8(blue))
}

fn clamp_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// Parse a Canon DNG EXIF maker-note blob into a TIFF IFD.
///
/// Canon stores the maker-note as a TIFF fragment whose value offsets are
/// relative to a base recorded in the blob's trailing bytes. Bio-Formats
/// (`DNGReader.initStandardMetadata`) reconstructs a self-contained buffer:
/// the last 4 bytes give `offset`; a new buffer of length `len + offset - 8`
/// is built, the trailing 8 bytes (a mini-TIFF header: byte-order, magic,
/// first-IFD pointer) are copied to position 0, and the leading `len - 8`
/// body bytes are copied to position `offset`. The result is then parsed as a
/// standalone TIFF and its first IFD returned. Returns `None` on any malformed
/// input (matching Java, which logs and continues).
fn parse_canon_maker_note(data: &[u8], little_endian: bool) -> Option<Ifd> {
    if data.len() < 8 {
        return None;
    }
    let n = data.len();
    let off_bytes = &data[n - 4..n];
    let offset = if little_endian {
        u32::from_le_bytes([off_bytes[0], off_bytes[1], off_bytes[2], off_bytes[3]]) as usize
    } else {
        u32::from_be_bytes([off_bytes[0], off_bytes[1], off_bytes[2], off_bytes[3]]) as usize
    };

    // Java: new byte[b.length + offset - 8]. Guard against pathological offsets.
    let new_len = (n + offset).checked_sub(8)?;
    if offset < 8 || new_len < n {
        return None;
    }
    let mut buf = vec![0u8; new_len];
    // Trailing 8 bytes (mini-TIFF header) -> start.
    buf[0..8].copy_from_slice(&data[n - 8..n]);
    // Leading body -> position `offset`.
    if offset + (n - 8) > buf.len() {
        return None;
    }
    buf[offset..offset + (n - 8)].copy_from_slice(&data[0..n - 8]);

    let mut parser = TiffParser::new(std::io::Cursor::new(buf)).ok()?;
    let _ = little_endian; // header in `buf` dictates endianness, as in Java.
    parser
        .read_ifd(parser.first_ifd_offset)
        .ok()
        .map(|(ifd, _)| ifd)
}

// ---- FormatReader impl ----

impl crate::common::reader::FormatReader for TiffReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        matches!(
            ext.as_deref(),
            // Java TiffReader.TIFF_SUFFIXES
            Some("tif") | Some("tiff") | Some("tf2") | Some("tf8") | Some("btf")
        )
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        if header.len() < 4 {
            return false;
        }
        // II 42 00 or MM 00 42 — classic TIFF
        // II 43 00 or MM 00 43 — BigTIFF
        (header[0..2] == [0x49, 0x49] || header[0..2] == [0x4D, 0x4D])
            && (header[2..4] == [42, 0]
                || header[2..4] == [0, 42]
                || header[2..4] == [43, 0]
                || header[2..4] == [0, 43])
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        let mapped = self.mapped_bytes.take();
        // Synthetic IFD indices and active companion readers belong to the previous file.
        self.close()?;
        self.path = Some(path.to_path_buf());
        let base_dir = path.parent();

        // ── companion.ome: the file IS an OME-XML metadata document whose pixels
        // live in companion TIFFs (Java OMETiffReader.initFile ~:511-530). It is
        // not itself a TIFF, so open the first referenced companion TIFF to get
        // the IFD chain and read external planes from there.
        if mapped.is_none() && has_companion_ome_suffix(path) {
            let xml = crate::common::io::read_to_string(path).map_err(BioFormatsError::Io)?;
            return self.init_from_external_ome_xml(&xml, base_dir);
        }

        let stream = match mapped {
            Some(bytes) => TiffStream::Bytes(std::io::Cursor::new(bytes)),
            None => TiffStream::File(BufReader::new(
                File::open(path).map_err(BioFormatsError::Io)?,
            )),
        };
        let parser = TiffParser::new(stream)?;
        let little_endian = parser.little_endian;

        // We need to read IFDs. Move parser into a temporary to call read_ifds.
        let mut tf = TiffFile {
            sub_indices: HashMap::new(),
            range_file_len: None,
            parser,
            ifds: Vec::new(),
        };
        tf.ifds = if self.ndpi_64bit {
            tf.parser.read_ifds_ndpi64()?
        } else {
            tf.parser.read_ifds()?
        };
        if tf.ifds.is_empty() {
            return Err(BioFormatsError::Format(
                "TIFF file contains no readable IFDs".into(),
            ));
        }
        for ifd in &tf.ifds {
            Self::ifd_info(ifd, little_endian)?;
        }
        // BaseTiffReader.initMetadata -> initStandardMetadata, over Java's
        // `ifds` (no NewSubfileType == 1 thumbnails unless there is a single
        // IFD) before TiffReader.initStandardMetadata appends ImageJ planes.
        {
            let ifds: Vec<&Ifd> = if tf.ifds.len() <= 1 {
                tf.ifds.iter().collect()
            } else {
                tf.ifds
                    .iter()
                    .filter(|ifd| ifd.get_u32(tag::NEW_SUBFILE_TYPE) != Some(1))
                    .collect()
            };
            let mut global = HashMap::new();
            Self::base_init_standard_metadata(
                &ifds,
                &tf.ifds,
                &mut tf.parser,
                self.metadata_options.level,
                &mut global,
            );
            self.global_metadata = global;
            // BaseTiffReader.initMetadataStore: `if (ifds.get(0)
            // .containsKey(IFD.EXIF))`, exif = getExifIFDs().get(0).
            self.exif = None;
            if ifds
                .first()
                .is_some_and(|ifd| ifd.entries.contains_key(&tag::EXIF))
            {
                let exif_offset = tf
                    .ifds
                    .iter()
                    .map(|ifd| ifd.get_u64(tag::EXIF).unwrap_or(0))
                    .find(|&offset| offset != 0);
                if let Some(Ok((exif, _))) = exif_offset.map(|offset| tf.parser.read_ifd(offset)) {
                    self.exif = Some(exif);
                }
            }
        }
        // Java TiffReader.initStandardMetadata: ImageJ saves stacks larger
        // than 4 GB as one IFD followed by all pixel data. Since we know
        // where the pixel data is, create fake IFDs for the other planes.
        // Unlike Java, stop at the declared `images=` count.
        // Java reaches this branch only when slices * channels * frames
        // does not already match the single IFD.
        let comment = tf.ifds[0]
            .get_str(tag::IMAGE_DESCRIPTION)
            .filter(|comment| check_comment_imagej(comment));
        let [images, slices, channels, frames] = ["images=", "slices=", "channels=", "frames="]
            .map(|key| {
                comment
                    .and_then(|comment| {
                        comment
                            .split('\n')
                            .find_map(|token| token.strip_prefix(key))
                            .and_then(|value| value.trim().parse::<u64>().ok())
                    })
                    .unwrap_or(1)
            });
        if tf.ifds.len() == 1
            && images > 1
            && slices.saturating_mul(channels).saturating_mul(frames) > 1
            && tf.ifds[0].compression() == Compression::None
            && !tf.ifds[0].is_tiled()
        {
            let mut first_ifd = tf.ifds[0].clone();
            first_ifd.entries.remove(&tag::IMAGE_DESCRIPTION);
            // Java's IFD copy constructor shares values; a Rust clone copies
            // them per plane. ImageJ's metadata tags (Java IMAGEJ_TAG 50839
            // and its 50838 byte counts) can hold megabytes of Info/overlay
            // data and are read only from the first IFD.
            first_ifd.entries.remove(&50838);
            first_ifd.entries.remove(&50839);
            let info = Self::ifd_info(&first_ifd, little_endian)?;
            let plane_size = u64::from(info.width)
                * u64::from(info.height)
                * u64::from(info.samples_per_pixel)
                * info.pixel_type.bytes_per_sample() as u64;
            let strip_offsets = info.strip_offsets.clone();
            let strip_byte_counts = info.strip_byte_counts.clone();
            if let (Some(&last_offset), Some(&last_count)) =
                (strip_offsets.last(), strip_byte_counts.last())
            {
                let end_of_first_plane = last_offset.saturating_add(last_count);
                let length = tf.parser.reader.length()?;
                let total_bytes = length.saturating_sub(end_of_first_plane);
                let total_planes = (total_bytes / plane_size.max(1) + 1).min(images);
                let mut prev_offsets = strip_offsets;
                for _ in 1..total_planes {
                    let mut offsets = vec![0u64; prev_offsets.len()];
                    offsets[0] = prev_offsets[prev_offsets.len() - 1].saturating_add(last_count);
                    for j in 1..offsets.len() {
                        offsets[j] = offsets[j - 1].saturating_add(strip_byte_counts[j - 1]);
                    }
                    let mut ifd = first_ifd.clone();
                    ifd.entries
                        .insert(tag::STRIP_OFFSETS, IfdValue::Long8(offsets.clone()));
                    tf.ifds.push(ifd);
                    prev_offsets = offsets;
                }
            }
        }
        self.series = Self::build_series(
            &tf.ifds,
            little_endian,
            self.thumbnail_ifds_hidden,
            self.metadata_options.level,
        );
        if self.series.is_empty() {
            return Err(BioFormatsError::Format(
                "TIFF file contains no readable image series".into(),
            ));
        }
        if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
            for series in &mut self.series {
                series.metadata.series_metadata.insert(
                    "image_name".to_string(),
                    crate::common::metadata::MetadataValue::String(file_name.to_string()),
                );
            }
        }
        // Detect OME-TIFF: OME-XML is stored in the first IFD's ImageDescription.
        self.ome_xml = self
            .series
            .first()
            .and_then(|s| s.metadata.series_metadata.get("ImageDescription"))
            .and_then(|v| {
                if let crate::common::metadata::MetadataValue::String(s) = v {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .filter(|desc| is_ome_xml_description(desc))
            .map(str::to_owned);

        // ── Binary-only OME-TIFF: the inline OME-XML is just a pointer to an
        // external companion OME-XML that holds the real metadata (Java
        // OMETiffReader.initFile ~:537-569, <BinaryOnly MetadataFile="...">).
        if let Some(xml) = self.ome_xml.clone() {
            if let Some(meta_file) = binary_only_metadata_file(&xml) {
                if let Some(meta_path) = resolve_companion_path(base_dir, &meta_file) {
                    if let Ok(full_xml) = read_metadata_companion(&meta_path) {
                        // Companions are resolved relative to the metadata file's
                        // directory (Java sets dir = path.getParentFile()).
                        let meta_dir = meta_path.parent().map(Path::to_path_buf);
                        self.ome_xml = Some(full_xml.clone());
                        if let Some(ome_series) = Self::build_ome_series(
                            &tf.ifds,
                            &full_xml,
                            little_endian,
                            meta_dir.as_deref(),
                            Some(path),
                        )? {
                            self.series = ome_series;
                        }
                        self.file = Some(tf);
                        self.current_series = 0;
                        self.current_resolution = 0;
                        self.current_public_series = 0;
                        self.current_resolution_metadata = None;
                        self.parse_sub_ifds()?;
                        self.synthesize_jpeg2000_sub_ifds()?;
                        self.add_nikon_raw_sub_ifd_series()?;
                        return Ok(());
                    }
                }
            }
        }

        if let Some(xml) = self.ome_xml.as_deref() {
            if let Some(ome_series) =
                Self::build_ome_series(&tf.ifds, xml, little_endian, base_dir, Some(path))?
            {
                self.series = ome_series;
            }
        }
        self.file = Some(tf);
        self.current_series = 0;
        self.current_resolution = 0;
        self.current_public_series = 0;
        self.current_resolution_metadata = None;
        // Parse SubIFD chains for pyramid support
        self.parse_sub_ifds()?;
        self.synthesize_jpeg2000_sub_ifds()?;
        self.add_nikon_raw_sub_ifd_series()?;
        // Java TiffReader (behind TiffDelegateReader) only: OME-TIFF belongs
        // to OMETiffReader, vendor wrappers merge `global_metadata` themselves.
        if self.thumbnail_ifds_hidden && self.ome_xml.is_none() {
            self.init_standard_metadata();
        } else if self.base_tiff_metadata {
            for series in &mut self.series {
                for (key, value) in &self.global_metadata {
                    series
                        .metadata
                        .series_metadata
                        .entry(key.clone())
                        .or_insert_with(|| value.clone());
                }
            }
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.ndpi_strip = std::sync::Mutex::new(None);
        self.active_layout = Mutex::new(None);
        self.file = None;
        self.described_series = None;
        self.series.clear();
        self.current_series = 0;
        self.current_resolution = 0;
        self.current_public_series = 0;
        self.current_resolution_metadata = None;
        self.ome_xml = None;
        self.path = None;
        self.companion_readers = Default::default();
        self.external_sub_ifds.clear();
        self.synthetic_jpeg2000_ifds.clear();
        self.global_metadata.clear();
        self.exif = None;
        Ok(())
    }

    fn set_metadata_options(&mut self, options: crate::common::metadata::MetadataOptions) {
        self.metadata_options = options;
    }

    fn series_count(&self) -> usize {
        self.public_series_count()
    }

    fn set_series(&mut self, series: usize) -> Result<()> {
        let Some((core_series, resolution)) = self.public_series_to_core(series) else {
            return Err(BioFormatsError::SeriesOutOfRange(series));
        };
        let metadata = if resolution == 0 {
            None
        } else {
            Some(self.metadata_at(core_series, resolution)?)
        };
        self.select_description(core_series);
        self.current_series = core_series;
        self.current_resolution = resolution;
        self.current_public_series = series;
        self.current_resolution_metadata = metadata;
        Ok(())
    }

    fn series(&self) -> usize {
        self.current_public_series
    }

    fn metadata(&self) -> &crate::common::metadata::ImageMetadata {
        if let Some(meta) = &self.current_resolution_metadata {
            return meta;
        }
        self.series
            .get(self.current_series)
            .map(|series| &series.metadata)
            .unwrap_or(crate::common::reader::uninitialized_metadata())
    }

    fn open_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if self.ome_slot_without_local_ifd(plane_index) {
            let m = self.metadata();
            return self.open_bytes_region(plane_index, 0, 0, m.size_x, m.size_y);
        }
        if let Some(ext) = self.external_plane_for(plane_index) {
            let (w, h) = {
                let m = self.metadata();
                (m.size_x, m.size_y)
            };
            return match self.read_external_plane(&ext, 0, 0, w, h) {
                Ok(bytes) => Ok(bytes),
                Err(BioFormatsError::PlaneOutOfRange(_)) => self.blank_plane_region(0, 0, w, h),
                Err(err) => Err(err),
            };
        }
        let ifd_index = self.resolve_ifd_index(plane_index)?;
        let file = self.file.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let ifd = &file.ifds[ifd_index];
        let w = ifd.image_width().unwrap_or(0);
        let h = ifd.image_length().unwrap_or(0);
        self.get_samples(ifd_index, 0, 0, w, h)
    }

    fn open_bytes_region(
        &mut self,
        plane_index: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<Vec<u8>> {
        if let Some(ext) = self.external_plane_for(plane_index) {
            return match self.read_external_plane(&ext, x, y, w, h) {
                Ok(bytes) => Ok(bytes),
                Err(BioFormatsError::PlaneOutOfRange(_)) => self.blank_plane_region(x, y, w, h),
                Err(err) => Err(err),
            };
        }
        if self.ome_slot_without_local_ifd(plane_index) {
            return self.blank_plane_region(x, y, w, h);
        }
        let ifd_index = self.resolve_ifd_index(plane_index)?;
        self.get_samples(ifd_index, x, y, w, h)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        // Return a small center crop (max 256x256) as a thumbnail.
        if self.ome_slot_without_local_ifd(plane_index)
            || self.external_plane_for(plane_index).is_some()
        {
            let (w, h) = {
                let m = self.metadata();
                (m.size_x, m.size_y)
            };
            let tw = w.min(256);
            let th = h.min(256);
            let tx = (w - tw) / 2;
            let ty = (h - th) / 2;
            return self.open_bytes_region(plane_index, tx, ty, tw, th);
        }
        let ifd_index = self.resolve_ifd_index(plane_index)?;
        let file = self.file.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        let ifd = &file.ifds[ifd_index];
        let w = ifd.image_width().unwrap_or(0);
        let h = ifd.image_length().unwrap_or(0);
        let tw = w.min(256);
        let th = h.min(256);
        let tx = (w - tw) / 2;
        let ty = (h - th) / 2;
        self.get_samples(ifd_index, tx, ty, tw, th)
    }

    fn lookup_table(&mut self, plane: u32) -> Result<Option<crate::LookupTable>> {
        if let Some(ext) = self.external_plane_for(plane) {
            return match self.with_tile_companion(&ext, plane, |ifd, _, _| Ok(ifd_palette(ifd))) {
                Err(BioFormatsError::PlaneOutOfRange(_)) => Ok(None),
                result => result,
            };
        }
        // A declared blank OME plane has no physical ColorMap. Keep
        // rejecting out-of-range logical indices as for pixel reads.
        if self.ome_slot_without_local_ifd(plane) {
            return Ok(None);
        }
        let idx = self.resolve_ifd_index(plane)?;
        Ok(self.ifd(idx).and_then(ifd_palette))
    }

    fn tile_grid(&self, plane: u32) -> Result<crate::TileGrid> {
        let grid = |ifd: &Ifd, path: &Path, le| {
            if let Some(grid) = self.with_ndpi_tiles(plane, ifd, path, le, |s| Ok(s.tiles.grid))? {
                return Ok(grid);
            }
            Self::ifd_tile_grid(ifd)
        };
        if let Some(ext) = self.external_plane_for(plane) {
            return self.with_tile_companion(&ext, plane, |ifd, _, le| grid(ifd, &ext.path, le));
        }
        let index = self.compressed_ifd_index(plane)?;
        grid(
            self.ifd(index)
                .ok_or(BioFormatsError::PlaneOutOfRange(plane))?,
            self.path
                .as_deref()
                .ok_or(BioFormatsError::NotInitialized)?,
            self.is_little_endian(),
        )
    }

    fn open_compressed_bytes(&mut self, plane: u32, col: u32, row: u32) -> Result<Option<Vec<u8>>> {
        let ndpi = |ifd: &Ifd, path: &Path, le| {
            if ifd.planar_configuration() == 2 && ifd.samples_per_pixel() > 1 {
                return Err(BioFormatsError::UnsupportedFormat(
                    "Planar RGB compressed TIFF tiles".into(),
                ));
            }
            self.with_ndpi_tiles(plane, ifd, path, le, |s| {
                s.tiles.compressed_tile(&mut s.file, col, row)
            })
        };
        if let Some(ext) = self.external_plane_for(plane) {
            return self.with_tile_companion(&ext, plane, |ifd, reader, le| {
                if let Some(bytes) = ndpi(ifd, &ext.path, le)? {
                    return Ok(bytes);
                }
                Self::read_stored_tile(ifd, reader, le, col, row)
            });
        }
        let index = self.compressed_ifd_index(plane)?;
        let ifd = self
            .ifd(index)
            .ok_or(BioFormatsError::PlaneOutOfRange(plane))?;
        let path = self
            .path
            .as_deref()
            .ok_or(BioFormatsError::NotInitialized)?;
        if let Some(bytes) = ndpi(ifd, path, self.is_little_endian())? {
            return Ok(bytes);
        }
        let file = self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?;
        Self::read_stored_tile(
            &file.ifds[index],
            &mut file.parser.reader,
            file.parser.little_endian,
            col,
            row,
        )
    }

    fn compressed_level_info(
        &self,
        plane_index: u32,
        level: u32,
    ) -> Result<CompressedExtractionSupport> {
        let level_usize = self.core_resolution(level as usize)?;
        let s = self.series.get(self.current_series).ok_or_else(|| {
            BioFormatsError::Format(format!(
                "TIFF reader has no initialized series for current series {}",
                self.current_series
            ))
        })?;
        if s.external_planes
            .get(plane_index as usize)
            .and_then(|p| p.as_ref())
            .is_some()
        {
            return Ok(CompressedExtractionSupport::NotSupported {
                reason: "compressed extraction for multi-file OME-TIFF companion planes is not supported".into(),
            });
        }
        let ifd_index = self.resolve_ifd_index_at(self.current_series, level_usize, plane_index)?;
        self.compressed_info_for_ifd(ifd_index, plane_index, level)
    }

    fn read_compressed_tile(
        &mut self,
        plane_index: u32,
        level: u32,
        col: u64,
        row: u64,
        preferred_modes: &[CompressedTileMode],
    ) -> Result<CompressedTile> {
        let level_usize = self.core_resolution(level as usize)?;
        let s = self.series.get(self.current_series).ok_or_else(|| {
            BioFormatsError::Format(format!(
                "TIFF reader has no initialized series for current series {}",
                self.current_series
            ))
        })?;
        if s.external_planes
            .get(plane_index as usize)
            .and_then(|p| p.as_ref())
            .is_some()
        {
            return Err(BioFormatsError::UnsupportedFormat(
                "compressed extraction for multi-file OME-TIFF companion planes is not supported"
                    .into(),
            ));
        }
        let ifd_index = self.resolve_ifd_index_at(self.current_series, level_usize, plane_index)?;
        self.compressed_tile_for_ifd(ifd_index, plane_index, level, col, row, preferred_modes)
    }

    fn resolution_count(&self) -> usize {
        if self.flattened_resolutions {
            1
        } else {
            self.resolution_count_for_series(self.current_series)
        }
    }

    fn set_resolution(&mut self, level: usize) -> Result<()> {
        let resolution = self.core_resolution(level)?;
        if resolution != self.current_resolution {
            let metadata = if resolution == 0 {
                None
            } else {
                Some(self.metadata_at(self.current_series, resolution)?)
            };
            self.current_resolution = resolution;
            self.current_resolution_metadata = metadata;
        }
        Ok(())
    }

    fn resolution(&self) -> usize {
        if self.flattened_resolutions {
            0
        } else {
            self.current_resolution
        }
    }

    fn has_flattened_resolutions(&self) -> bool {
        self.flattened_resolutions
    }

    fn set_flattened_resolutions(&mut self, flattened: bool) -> Result<()> {
        if self.file.is_some() {
            return Err(BioFormatsError::Format(
                "set_flattened_resolutions must be called before set_id".into(),
            ));
        }
        self.flattened_resolutions = flattened;
        Ok(())
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        if let Some(xml) = self.ome_xml.as_deref() {
            let mut ome = crate::common::ome_metadata::OmeMetadata::from_ome_xml(xml);
            self.project_ome_levels(&mut ome);
            return Some(ome);
        }
        // BaseTiffReader.initMetadataStore describes image 0 from `ifds.get(0)`
        // whatever the current series is.
        let meta = &self.series.first()?.metadata;
        let mut ome = crate::common::ome_metadata::OmeMetadata::from_image_metadata(meta);
        // MetadataTools.populatePixels(store, this, exif != null): every
        // series, named after the current file plus " #n" when there are
        // several, with Plane Z/C/T when the first IFD has EXIF data.
        let series_count = self.public_series_count();
        let file_name = self
            .current_file()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::to_string)
            .or_else(|| ome.images.first().and_then(|image| image.name.clone()));
        for i in 0..series_count {
            let (series, resolution) = self.public_series_to_core(i)?;
            let level;
            let meta = if resolution == 0 {
                &self.series[series].metadata
            } else {
                level = self.metadata_at(series, resolution).ok()?;
                &level
            };
            if i > 0 {
                ome.populate_pixels(meta, i).ok()?;
            }
            if series_count > 1 {
                if let Some(name) = &file_name {
                    ome.images[i].name = Some(format!("{name} #{}", i + 1));
                }
            }
            if self.exif.is_some() && ome.images[i].planes.is_empty() {
                // FormatReader.getEffectiveSizeC()
                let size_c = (meta.image_count / (meta.size_z * meta.size_t).max(1)).max(1);
                ome.images[i].planes = (0..meta.image_count)
                    .map(|q| {
                        let (z, c, t) = crate::common::ome_metadata::zct_coords_from_order(
                            meta.dimension_order,
                            meta.size_z.max(1),
                            size_c,
                            meta.size_t.max(1),
                            q,
                        );
                        crate::common::ome_metadata::OmePlane {
                            the_z: z,
                            the_c: c,
                            the_t: t,
                            ..Default::default()
                        }
                    })
                    .collect();
            }
        }
        // BaseTiffReader.initMetadataStore: format the creation date to
        // ISO 8601 and store it as image 0's AcquisitionDate.
        let creation_date = self.get_image_creation_date().and_then(|date| {
            crate::common::date_tools::format_date_formats(date, &DATE_FORMATS, Some("."))
        });
        if let (Some(date), Some(image)) = (creation_date, ome.images.get_mut(0)) {
            image.acquisition_date = Some(date);
        }
        // populate Experimenter
        const ARTIST: u16 = 315;
        const HOST_COMPUTER: u16 = 316;
        let first_ifd = self.first_ifd().filter(|_| {
            self.metadata_options.level != crate::common::metadata::MetadataLevel::Minimal
        });
        if let Some(first_ifd) = first_ifd {
            if let Some(artist) = first_ifd.get_str(ARTIST) {
                let (first_name, last_name) = match artist.find(' ') {
                    None => (None, artist.to_string()),
                    Some(ndx) => (
                        Some(artist[..ndx].to_string()),
                        artist[ndx + 1..].to_string(),
                    ),
                };
                ome.experimenters = vec![crate::common::ome_metadata::OmeExperimenter {
                    user_name: None,
                    id: Some(crate::common::ome_metadata::create_lsid(
                        "Experimenter",
                        &[0],
                    )),
                    first_name,
                    last_name: Some(last_name),
                    email: first_ifd.get_str(HOST_COMPUTER).map(str::to_string),
                    institution: None,
                }];
            }
        }
        if let Some(image) = ome.images.get_mut(0) {
            if let Some(crate::common::metadata::MetadataValue::Float(value)) =
                meta.series_metadata.get("PhysicalSizeX")
            {
                image.physical_size_x = Some(*value);
            }
            if let Some(crate::common::metadata::MetadataValue::String(unit)) =
                meta.series_metadata.get("PhysicalSizeXUnit")
            {
                image.physical_size_x_unit = Some(unit.clone());
            }
            if let Some(crate::common::metadata::MetadataValue::Float(value)) =
                meta.series_metadata.get("PhysicalSizeY")
            {
                image.physical_size_y = Some(*value);
            }
            if let Some(crate::common::metadata::MetadataValue::String(unit)) =
                meta.series_metadata.get("PhysicalSizeYUnit")
            {
                image.physical_size_y_unit = Some(unit.clone());
            }
            // TiffReader.populateMetadataStoreImageJ: setPixelsPhysicalSizeZ
            // from the ImageJ `spacing=` value (stored by parse_comment_imagej).
            if let Some(crate::common::metadata::MetadataValue::Float(value)) =
                meta.series_metadata.get("PhysicalSizeZ")
            {
                // FormatTools.getPhysicalSizeZ(zDepth): micrometres, null for 0
                image.physical_size_z =
                    crate::common::ome_metadata::get_physical_size(*value, None).map(|(v, _)| v);
            }
        }
        // BaseTiffReader.initMetadataStore: unless MINIMUM, an EXIF
        // ExposureTime rational is every image 0 plane's exposure (seconds).
        const EXPOSURE_TIME: u16 = 33434;
        if let (Some(IfdValue::Rational(exposure)), Some(image)) = (
            self.exif
                .as_ref()
                .filter(|_| {
                    self.metadata_options.level != crate::common::metadata::MetadataLevel::Minimal
                })
                .and_then(|exif| exif.entries.get(&EXPOSURE_TIME)),
            ome.images.get_mut(0),
        ) {
            if let Some(&(numerator, denominator)) = exposure.first() {
                // TiffRational.doubleValue()
                let exposure = if denominator == 0 {
                    f64::MAX
                } else {
                    numerator as f64 / denominator as f64
                };
                for plane in image.planes.iter_mut().take(meta.image_count as usize) {
                    plane.exposure_time = Some(exposure);
                }
            }
        }
        Some(ome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values: Java 8.5.0 ImageReader.getGlobalMetadata() on the
    // same synthetic TIFFs (.tmp/bs-tiffmeta oracle harness).
    #[test]
    fn base_tiff_standard_metadata_matches_java_global_metadata() {
        use crate::common::metadata::MetadataValue;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rich.tif");
        fs::write(
            &path,
            tiny_tiff_with_ascii_tags(&[
                (tag::SOFTWARE, "MySoft 1.0"),
                (tag::DATE_TIME, "2019:03:04 05:06:07"),
                (tag::ARTIST, "Jane Q Doe"),
                (tag::MAKE, "Acme"),
                (tag::PAGE_NAME, "first page"),
            ]),
        )
        .unwrap();
        let mut reader = TiffReader::new();
        reader.set_thumbnail_ifds_hidden(true);
        reader.set_id(&path).unwrap();
        let meta = &reader.metadata().series_metadata;
        let s = |key: &str| match meta.get(key) {
            Some(MetadataValue::String(v)) => Some(v.clone()),
            Some(MetadataValue::Int(v)) => Some(v.to_string()),
            _ => None,
        };
        assert_eq!(s("Software").as_deref(), Some("MySoft 1.0"));
        assert_eq!(s("DateTime").as_deref(), Some("2019:03:04 05:06:07"));
        assert_eq!(s("Artist").as_deref(), Some("Jane Q Doe"));
        assert_eq!(s("Instrument Make").as_deref(), Some("Acme"));
        assert_eq!(s("PageName #0").as_deref(), Some("first page"));
        assert_eq!(s("Compression").as_deref(), Some("Uncompressed"));
        assert_eq!(
            s("PhotometricInterpretation").as_deref(),
            Some("BlackIsZero")
        );
        assert_eq!(
            s("MetaDataPhotometricInterpretation").as_deref(),
            Some("Monochrome")
        );
        assert_eq!(s("MetaMorph").as_deref(), Some("no"));
        assert_eq!(s("NumberOfChannels").as_deref(), Some("1"));
        assert_eq!(s("ImageWidth").as_deref(), Some("1"));
        // putInt("Make") on an ASCII value: getIFDIntValue is -1, skipped.
        assert!(meta.get("Make").is_none());

        // MetadataLevel.MINIMUM: addGlobalMeta drops everything.
        let mut minimal = TiffReader::new();
        minimal.set_thumbnail_ifds_hidden(true);
        crate::common::reader::FormatReader::set_metadata_options(
            &mut minimal,
            crate::common::metadata::MetadataOptions {
                level: crate::common::metadata::MetadataLevel::Minimal,
                original_metadata: false,
            },
        );
        minimal.set_id(&path).unwrap();
        let meta = &minimal.metadata().series_metadata;
        for key in ["Software", "Compression", "MetaMorph", "PageName #0"] {
            assert!(meta.get(key).is_none(), "{key} present at Minimal");
        }
        assert!(minimal.global_metadata().is_empty());
        assert!(minimal.ome_metadata().unwrap().experimenters.is_empty());
    }

    #[test]
    fn base_tiff_value_rendering_matches_java_put() {
        use crate::common::metadata::MetadataValue;
        let mut ifd = Ifd::default();
        ifd.entries
            .insert(tag::PAGE_NUMBER, IfdValue::Short(vec![0, 1]));
        ifd.entries
            .insert(tag::S_MAX_SAMPLE_VALUE, IfdValue::Short(vec![200, 201]));
        ifd.entries
            .insert(tag::SOFTWARE, IfdValue::Ascii("Soft\n".into()));
        ifd.entries.insert(
            tag::WHITE_POINT,
            IfdValue::Rational(vec![(313, 1000), (329, 1000)]),
        );
        ifd.entries
            .insert(tag::X_RESOLUTION, IfdValue::Rational(vec![(300, 2)]));
        ifd.entries
            .insert(tag::TILE_OFFSETS, IfdValue::Long8(vec![16, 32]));
        let mut meta = HashMap::new();
        TiffReader::put_string(&mut meta, "PageNumber", &ifd, tag::PAGE_NUMBER);
        TiffReader::put_ifd(&mut meta, "SMaxSampleValue", &ifd, tag::S_MAX_SAMPLE_VALUE);
        TiffReader::put_ifd(&mut meta, "Software", &ifd, tag::SOFTWARE);
        TiffReader::put_int(&mut meta, "WhitePoint", &ifd, tag::WHITE_POINT);
        TiffReader::put_double(&mut meta, "XResolution", &ifd, tag::X_RESOLUTION);
        TiffReader::put_int(&mut meta, "TileOffsets", &ifd, tag::TILE_OFFSETS);
        let s = |key: &str| meta.get(key).map(ToString::to_string);
        assert_eq!(s("PageNumber").as_deref(), Some("0 1"));
        assert_eq!(s("SMaxSampleValue").as_deref(), Some("[200, 201]"));
        // Java String[] {"Soft", ""} from "Soft\0\0"
        assert_eq!(s("Software").as_deref(), Some("[Soft, ]"));
        assert!(matches!(
            meta.get("WhitePoint"),
            Some(MetadataValue::Int(0))
        ));
        assert!(matches!(meta.get("XResolution"), Some(MetadataValue::Float(v)) if *v == 150.0));
        // BigTIFF offsets are an OnDemandLongArray in Java: not an int.
        assert!(!meta.contains_key("TileOffsets"));

        let xml =
            parse_xml_metadata("<root>some <a x=\"1\" y=\"2\"><b>t</b><c><d>u</d></c></a></root>")
                .unwrap();
        assert_eq!(xml.get("a - x").map(String::as_str), Some("1"));
        assert_eq!(xml.get("a - b").map(String::as_str), Some("t"));
        assert_eq!(xml.get("a - b - c - d").map(String::as_str), Some("u"));
        assert!(parse_xml_metadata("<root><?xml version=\"1.0\"?><a/></root>").is_none());
        assert_eq!(super::super::ifd::get_ifd_tag_name(33434), "EXPOSURE_TIME");
        assert_eq!(super::super::ifd::get_ifd_tag_name(42016), "42016");
    }
    use crate::common::reader::FormatReader;
    use crate::common::writer::FormatWriter;
    use std::fs;

    #[test]
    fn subbyte_samples_cross_byte_boundaries_and_skip_row_padding() {
        for bits in [1u16, 2, 3, 4, 5, 6, 7] {
            let max = ((1u16 << bits) - 1) as u8;
            let mut packed = Vec::new();
            let mut expected = Vec::new();
            for start in [0u8, 3] {
                let mut row = 0u64;
                for i in 0..7 {
                    let value = (start + i) & max;
                    row = (row << bits) | u64::from(value);
                    expected.push(value);
                }
                let aligned = (row << (64 - 7 * bits)).to_be_bytes();
                packed.extend_from_slice(&aligned[..(7 * bits as usize).div_ceil(8)]);
            }
            assert_eq!(
                unpack_bytes_packed(&packed, 7, 2, 1, bits, true, 0..7).unwrap(),
                expected
            );
            assert_eq!(
                unpack_bytes_packed(&packed, 7, 2, 1, bits, true, 3..6).unwrap(),
                [&expected[3..6], &expected[10..13]].concat()
            );
        }
    }

    #[test]
    fn strip_window_visits_only_intersecting_rows() {
        assert_eq!(strip_window(99_999, 100_000, 1, 100_000), 99_999..100_000);
        assert_eq!(strip_window(5, 12, 4, 50), 1..3);
        assert_eq!(strip_window(7, 13, 4, 3), 1..3);
        assert!(strip_window(8, 10, 4, 2).is_empty());
        assert_eq!(strip_window(u32::MAX - 1, u32::MAX, 2, usize::MAX).len(), 1);
    }

    #[test]
    fn packed_strip_crop_preserves_sample_order_and_endianness() {
        let packed = [0xab, 0xcd, 0xef, 0x12, 0x30, 0x45, 0x06, 0x78, 0x9a, 0xb0];
        for le in [false, true] {
            let expected: Vec<_> = [0xdefu16, 0x123, 0x678, 0x9ab]
                .into_iter()
                .flat_map(|v| if le { v.to_le_bytes() } else { v.to_be_bytes() })
                .collect();
            assert_eq!(
                unpack_bytes_packed(&packed, 3, 2, 1, 12, le, 1..3).unwrap(),
                expected
            );
        }

        let page = TinyIfdSpec {
            width: 3,
            height: 2,
            bits_per_sample: 4,
            samples_per_pixel: 3,
            photometric: 2,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels: vec![0x12, 0x34, 0x56, 0x78, 0x90, 0xab, 0xcd, 0xef, 0x12, 0x30],
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("packed.tif");
        fs::write(&path, synthetic_tiff_chain(&[page])).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(),
            [4, 7, 13, 1, 5, 8, 14, 2, 6, 9, 15, 3]
        );
    }

    #[test]
    fn generic_tiff_levels_scale_pixel_size_per_axis_in_both_views() {
        use crate::common::metadata::MetadataValue;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibrated.tif");
        let mut meta = ImageMetadata {
            size_x: 4,
            size_y: 3,
            ..Default::default()
        };
        meta.series_metadata
            .insert("PhysicalSizeX".into(), MetadataValue::Float(0.25));
        meta.series_metadata
            .insert("PhysicalSizeY".into(), MetadataValue::Float(0.5));
        let mut writer = crate::tiff::PyramidOmeTiffWriter::new().with_ome_xml("generic".into());
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&path).unwrap();
        writer.save_bytes(0, &[1; 12]).unwrap();
        writer.add_resolution_level(vec![vec![2; 4]]);
        writer.close().unwrap();
        for flat in [false, true] {
            let mut reader = TiffReader::new();
            reader.set_flattened_resolutions(flat).unwrap();
            reader.set_id(&path).unwrap();
            if flat {
                reader.set_series(1).unwrap();
            } else {
                reader.set_resolution(1).unwrap();
            }
            // The current level's own calibration is scaled per axis.
            let level = |r: &TiffReader| {
                let meta = r.metadata();
                let size = |key: &str| match meta.series_metadata.get(key) {
                    Some(MetadataValue::Float(v)) => Some(*v),
                    _ => None,
                };
                (size("PhysicalSizeX"), size("PhysicalSizeY"))
            };
            assert_eq!(level(&reader), (Some(0.5), Some(0.75)));
            // BaseTiffReader.initMetadataStore calibrates image 0 from the
            // first IFD only, whichever series or resolution is current;
            // populatePixels adds a bare Image for every other series.
            let sizes = |r: &TiffReader| {
                let ome = r.ome_metadata().unwrap();
                ome.images
                    .iter()
                    .map(|i| (i.physical_size_x, i.physical_size_y))
                    .collect::<Vec<_>>()
            };
            let expected = if flat {
                vec![(Some(0.25), Some(0.5)), (None, None)]
            } else {
                vec![(Some(0.25), Some(0.5))]
            };
            assert_eq!(sizes(&reader), expected);
            reader.set_series(0).unwrap();
            assert_eq!(level(&reader), (Some(0.25), Some(0.5)));
            assert_eq!(sizes(&reader), expected);
            reader.flatten_resolutions_into_series().unwrap();
            assert!(reader.series[1].external_planes.is_empty());
            reader.set_series(1).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [2; 4]);
            assert_eq!(level(&reader), (Some(0.5), Some(0.75)));
            assert_eq!(sizes(&reader), [(Some(0.25), Some(0.5)), (None, None)]);
        }
    }

    #[test]
    fn ifd_x_resolution_matches_java_get_x_resolution() {
        use crate::tiff::ifd::{tag, IfdValue};
        let ifd_with = |unit: Option<u16>| {
            let mut ifd = Ifd::default();
            // 0.5 pixels per unit, as an ImageJ "unit=pixel" stack stores it
            ifd.entries.insert(
                tag::X_RESOLUTION,
                IfdValue::Rational(vec![(500_000, 1_000_000)]),
            );
            if let Some(unit) = unit {
                ifd.entries
                    .insert(tag::RESOLUTION_UNIT, IfdValue::Short(vec![unit]));
            }
            ifd
        };
        let size = |unit| ifd_with(unit).get_x_resolution();
        assert_eq!(size(Some(1)), 2.0); // none: 1 / resolution
        assert_eq!(size(None), 2.0); // missing tag: Java multiplier 1, not inch
        assert_eq!(size(Some(2)), 50_800.0); // inch
        assert_eq!(size(Some(3)), 20_000.0); // cm
        assert_eq!(Ifd::default().get_x_resolution(), 0.0);
    }

    #[test]
    fn resolution_unit_from_comment_matches_java_regex() {
        use crate::tiff::ifd::{tag, IfdValue};
        let unit = |comment: &str| {
            let mut ifd = Ifd::default();
            ifd.entries
                .insert(tag::IMAGE_DESCRIPTION, IfdValue::Ascii(comment.to_string()));
            get_resolution_unit_from_comment(&ifd).map(str::to_string)
        };
        assert_eq!(
            unit("ImageJ=1.53t\nunit=pixel\nspacing=2.0\n").as_deref(),
            Some("pixel")
        );
        assert_eq!(unit("unit=micron\ncunit=nm\n").as_deref(), Some("nm")); // greedy: last
        assert_eq!(unit("unit=nm\nunit=µm\n").as_deref(), Some("nm")); // µ is not \w
        assert_eq!(unit("spacing=2.0"), None);
    }

    fn push_u16_le(data: &mut Vec<u8>, value: u16) {
        data.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32_le(data: &mut Vec<u8>, value: u32) {
        data.extend_from_slice(&value.to_le_bytes());
    }

    fn push_ifd_short(data: &mut Vec<u8>, tag: u16, value: u16) {
        push_u16_le(data, tag);
        push_u16_le(data, 3);
        push_u32_le(data, 1);
        push_u16_le(data, value);
        push_u16_le(data, 0);
    }

    fn push_ifd_long(data: &mut Vec<u8>, tag: u16, value: u32) {
        push_u16_le(data, tag);
        push_u16_le(data, 4);
        push_u32_le(data, 1);
        push_u32_le(data, value);
    }

    fn synthetic_jpeg_stripped_tiff() -> Vec<u8> {
        let compressed = [0xff, 0xd8, 0xff, 0xd9];
        let entry_count = 10u16;
        let pixel_offset = 8 + 2 + u32::from(entry_count) * 12 + 4;
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 2);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 2);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 7);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 2);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 3);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 2);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, compressed.len() as u32);
        push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
        push_u32_le(&mut data, 0);
        data.extend_from_slice(&compressed);
        data
    }
    fn synthetic_jpeg2000_tiff(jp2: &[u8], width: u32, height: u32) -> Vec<u8> {
        let entry_count = 10u16;
        let pixel_offset = 8 + 2 + u32::from(entry_count) * 12 + 4;
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, width);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, height);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 33003);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, height);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, jp2.len() as u32);
        push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
        push_u32_le(&mut data, 0);
        data.extend_from_slice(jp2);
        data
    }

    fn push_ifd_undefined(data: &mut Vec<u8>, tag: u16, value: &[u8], offset: u32) {
        push_u16_le(data, tag);
        push_u16_le(data, 7);
        push_u32_le(data, value.len() as u32);
        push_u32_le(data, offset);
    }

    fn classic_tiff_with_one_undefined_ifd(tag: u16, value: &[u8]) -> Vec<u8> {
        let value_offset = 26u32;
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, 1);
        push_ifd_undefined(&mut data, tag, value, value_offset);
        push_u32_le(&mut data, 0);
        data.extend_from_slice(value);
        data
    }

    fn synthetic_nikon_maker_note() -> Vec<u8> {
        let mut tag_150 = vec![0x46, 0x00];
        for predictor in [11, 22, 33, 44] {
            push_u16_le(&mut tag_150, predictor);
        }
        push_u16_le(&mut tag_150, 0);

        let nested = classic_tiff_with_one_undefined_ifd(
            super::super::nikon::MAKER_NOTE_COMPRESSION_TAG,
            &tag_150,
        );
        let mut maker_note = b"Nikon\0\x02\0\0\0".to_vec();
        maker_note.extend_from_slice(&nested);
        maker_note
    }

    /// A 300-byte TIFF whose single strip is a 9/7 codestream declaring
    /// 33000 x 33000 samples: a small crop cannot take the region path, and
    /// decoding the whole strip took 6.6 GB RSS / 139 s. The 1 GiB
    /// single-strip valve must still refuse it.
    #[test]
    fn huge_irreversible_jpeg2000_single_strip_window_is_refused() {
        let size = 33_000u32;
        let mut cs = vec![0xff, 0x4f, 0xff, 0x51, 0, 41, 0, 0];
        for v in [size, size, 0, 0, size, size, 0, 0] {
            cs.extend_from_slice(&v.to_be_bytes());
        }
        cs.extend_from_slice(&[0, 1, 7, 1, 1]);
        // COD: LRCP, one layer, no MCT, 5 levels, 64x64 blocks, 9/7.
        cs.extend_from_slice(&[0xff, 0x52, 0, 12, 0, 0, 0, 1, 0, 5, 4, 4, 0, 0]);
        // QCD: scalar expounded, 2 guard bits, 16 subbands.
        cs.extend_from_slice(&[0xff, 0x5c, 0, 35, 0x42]);
        for _ in 0..16 {
            cs.extend_from_slice(&0x4100u16.to_be_bytes());
        }
        cs.extend_from_slice(&[0xff, 0x90, 0, 10, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0x93]);
        cs.extend_from_slice(&[0; 64]);
        cs.extend_from_slice(&[0xff, 0xd9]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge97.tif");
        fs::write(&path, synthetic_jpeg2000_tiff(&cs, size, size)).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let err = reader.open_bytes_region(0, 100, 100, 16, 16).unwrap_err();
        assert!(err.to_string().contains("could not be windowed"), "{err}");
    }

    #[test]
    fn narrow_strip_window_allocates_only_requested_columns() {
        // A missing JPEG 2000 strip is zero-filled at window size. A full
        // row buffer here would exceed the 2 GiB allocation limit.
        let mut reader = TiffReader::new();
        reader
            .set_id_from_bytes(
                Path::new("wide.tif"),
                synthetic_jpeg2000_tiff(&[], 1_000_000, 3000),
            )
            .unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 123, 0, 2, 3000).unwrap(),
            vec![0; 6000]
        );
    }

    #[test]
    fn odd_jpeg2000_tiff_retains_native_edges_and_block_boundaries() {
        assert_eq!(reduced_grid(131, 131, 3, 1), (65, 65));
        assert_eq!(reduced_grid(18, 9, 0, 1), (10, 5));
        assert_eq!(reduced_grid(19, 9, 0, 2), (7, 3));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("odd.tif");
        let component = openjp2::ImageComponent::new(65, 67, 8, false, vec![23; 65 * 67]).unwrap();
        let image =
            openjp2::Image::new(65, 67, openjp2::ColorSpace::Unknown, vec![component]).unwrap();
        let bytes = openjp2::Encoder::new()
            .resolutions(4)
            .encode(&image)
            .unwrap();
        fs::write(&path, synthetic_jpeg2000_tiff(&bytes, 65, 67)).unwrap();
        let mut reader = TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        for (level, (w, h)) in [(65, 67), (33, 34), (17, 17), (9, 9)]
            .into_iter()
            .enumerate()
        {
            reader.set_resolution(level).unwrap();
            assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (w, h));
            assert_eq!(
                reader.open_bytes_region(0, w - 1, h - 1, 1, 1).unwrap(),
                [23]
            );
        }
    }

    /// One JPEG-2000 TIFF configuration for the window-decode regression test.
    #[derive(Clone, Copy, Debug)]
    struct J2kTiffCase {
        width: u32,
        height: u32,
        /// `Some((tw, th))` for tiles, else strips of `rows` rows.
        tile: Option<(u32, u32)>,
        rows: u32,
        spp: u16,
        planar: bool,
        prec: u8,
        signed: bool,
        little_endian: bool,
        origin: (u32, u32),
        irreversible: bool,
        photometric: u16,
    }

    /// Builds the TIFF and, per level 0..=3, the reference plane assembled
    /// from whole-block decodes exactly as the reader did before window
    /// decoding (planar output: channel, row, column; file byte order).
    fn j2k_tiff_case(case: J2kTiffCase) -> (Vec<u8>, Vec<(u32, u32, Vec<u8>)>) {
        let J2kTiffCase {
            width,
            height,
            tile,
            rows,
            spp,
            planar,
            prec,
            signed,
            ..
        } = case;
        let (bw, bh) = tile.unwrap_or((width, rows));
        let across = width.div_ceil(bw);
        let down = height.div_ceil(bh);
        let (ox, oy) = case.origin;
        let comps_per_block = if planar { 1 } else { spp as usize };
        let max = 1i64 << prec;
        // (codestream, block x, block y, first channel)
        let mut blocks = Vec::new();
        for channel in 0..if planar { spp as usize } else { 1 } {
            for by in 0..down {
                for bx in 0..across {
                    let block_h = if tile.is_some() {
                        bh
                    } else {
                        bh.min(height - by * bh)
                    };
                    let comps = (0..comps_per_block)
                        .map(|c| {
                            let ch = channel + c;
                            let data = (0..bw * block_h)
                                .map(|i| {
                                    let (px, py) = (bx * bw + i % bw, by * bh + i / bw);
                                    let v = (i64::from(px) * 29
                                        + i64::from(py) * 13
                                        + i64::from(px * py) % 7
                                        + ch as i64 * 501)
                                        % max;
                                    (if signed { v - max / 2 } else { v }) as i32
                                })
                                .collect();
                            openjp2::ImageComponent::new(bw, block_h, prec, signed, data).unwrap()
                        })
                        .collect();
                    let image =
                        openjp2::Image::new(bw, block_h, openjp2::ColorSpace::Unknown, comps)
                            .unwrap()
                            .with_origin(ox, oy);
                    let bytes = openjp2::Encoder::new()
                        .resolutions(4)
                        .irreversible(case.irreversible)
                        .encode(&image)
                        .unwrap();
                    blocks.push((bytes, bx, by, channel));
                }
            }
        }

        let bps = if prec <= 8 { 1usize } else { 2 };
        let mut levels = Vec::new();
        for reduce in 0..4u32 {
            let level = reduce as u8;
            let (rw, rtw) = reduced_grid(width, bw, ox, level);
            let (rh, rth) = reduced_grid(height, bh, oy, level);
            let mut plane = vec![0u8; spp as usize * (rw * rh) as usize * bps];
            for (bytes, bx, by, channel) in &blocks {
                let decoded = crate::common::codec::decompress_jpeg2000_with_endianness_and_reduce(
                    bytes,
                    case.little_endian,
                    reduce,
                )
                .unwrap();
                let block_h = if tile.is_some() {
                    rth
                } else {
                    rth.min(rh - by * rth)
                };
                for y in 0..block_h {
                    for x in 0..rtw {
                        let (px, py) = (bx * rtw + x, by * rth + y);
                        if px >= rw || py >= rh {
                            continue;
                        }
                        for c in 0..comps_per_block {
                            let src = (((y * rtw + x) as usize) * comps_per_block + c) * bps;
                            let dst = ((channel + c) * (rw * rh) as usize
                                + (py * rw + px) as usize)
                                * bps;
                            plane[dst..dst + bps].copy_from_slice(&decoded[src..src + bps]);
                        }
                    }
                }
            }
            if case.photometric == 0 {
                for v in &mut plane {
                    *v = 255 - *v;
                }
            }
            levels.push((rw, rh, plane));
        }

        // TIFF writer: entries sorted by tag, arrays out of line.
        let le = case.little_endian;
        let u16b = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let u32b = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let offsets_tag = if tile.is_some() {
            tag::TILE_OFFSETS
        } else {
            tag::STRIP_OFFSETS
        };
        let counts_tag = if tile.is_some() {
            tag::TILE_BYTE_COUNTS
        } else {
            tag::STRIP_BYTE_COUNTS
        };
        let bits = if prec == 12 { 12 } else { prec as u16 };
        let mut entries: Vec<(u16, u16, Vec<u32>)> = vec![
            (tag::IMAGE_WIDTH, 4, vec![width]),
            (tag::IMAGE_LENGTH, 4, vec![height]),
            (tag::BITS_PER_SAMPLE, 3, vec![u32::from(bits); spp as usize]),
            (tag::COMPRESSION, 3, vec![33003]),
            (
                tag::PHOTOMETRIC_INTERPRETATION,
                3,
                vec![u32::from(case.photometric)],
            ),
            (offsets_tag, 4, vec![0; blocks.len()]),
            (tag::SAMPLES_PER_PIXEL, 3, vec![u32::from(spp)]),
            (
                counts_tag,
                4,
                blocks.iter().map(|b| b.0.len() as u32).collect(),
            ),
            (
                tag::PLANAR_CONFIGURATION,
                3,
                vec![if planar { 2 } else { 1 }],
            ),
            (
                tag::SAMPLE_FORMAT,
                3,
                vec![if signed { 2 } else { 1 }; spp as usize],
            ),
        ];
        if let Some((tw, th)) = tile {
            entries.push((tag::TILE_WIDTH, 4, vec![tw]));
            entries.push((tag::TILE_LENGTH, 4, vec![th]));
        } else {
            entries.push((tag::ROWS_PER_STRIP, 4, vec![rows]));
        }
        if case.photometric == 3 {
            entries.push((tag::COLOR_MAP, 3, (0..3 * 256).map(|i| i * 85).collect()));
        }
        entries.sort_by_key(|e| e.0);
        let ifd_len = 2 + entries.len() as u32 * 12 + 4;
        let mut extra_pos = 8 + ifd_len;
        let mut extra_len = 0;
        for (_, ty, values) in &entries {
            let size = if *ty == 3 { 2 } else { 4 } * values.len() as u32;
            if size > 4 {
                extra_len += size;
            }
        }
        let mut block_pos = extra_pos + extra_len;
        for e in entries.iter_mut().filter(|e| e.0 == offsets_tag) {
            for (v, b) in e.2.iter_mut().zip(&blocks) {
                *v = block_pos;
                block_pos += b.0.len() as u32;
            }
        }
        let mut out = Vec::new();
        out.extend_from_slice(if le { b"II" } else { b"MM" });
        out.extend_from_slice(&u16b(42));
        out.extend_from_slice(&u32b(8));
        out.extend_from_slice(&u16b(entries.len() as u16));
        let mut extra = Vec::new();
        for (tag, ty, values) in &entries {
            out.extend_from_slice(&u16b(*tag));
            out.extend_from_slice(&u16b(*ty));
            out.extend_from_slice(&u32b(values.len() as u32));
            let mut payload = Vec::new();
            for &v in values {
                if *ty == 3 {
                    payload.extend_from_slice(&u16b(v as u16));
                } else {
                    payload.extend_from_slice(&u32b(v));
                }
            }
            if payload.len() <= 4 {
                payload.resize(4, 0);
                out.extend_from_slice(&payload);
            } else {
                out.extend_from_slice(&u32b(extra_pos));
                extra_pos += payload.len() as u32;
                extra.extend_from_slice(&payload);
            }
        }
        out.extend_from_slice(&u32b(0));
        out.extend_from_slice(&extra);
        for b in &blocks {
            out.extend_from_slice(&b.0);
        }
        (out, levels)
    }

    /// JPEG-2000 strips/tiles decode only the requested window, at the
    /// synthetic level's reduction. Every crop must equal the whole-block
    /// decode + crop the reader used before.
    #[test]
    fn jpeg2000_tiff_window_decode_matches_whole_block_crop() {
        let base = J2kTiffCase {
            width: 65,
            height: 67,
            tile: None,
            rows: 67,
            spp: 1,
            planar: false,
            prec: 8,
            signed: false,
            little_endian: true,
            origin: (0, 0),
            irreversible: false,
            photometric: 1,
        };
        let cases = [
            base,
            J2kTiffCase {
                origin: (3, 5),
                irreversible: true,
                ..base
            },
            J2kTiffCase {
                rows: 24,
                prec: 16,
                little_endian: false,
                ..base
            },
            J2kTiffCase {
                rows: 17,
                prec: 12,
                origin: (3, 5),
                ..base
            },
            J2kTiffCase {
                prec: 16,
                signed: true,
                origin: (3, 5),
                ..base
            },
            J2kTiffCase {
                spp: 3,
                photometric: 2,
                ..base
            },
            J2kTiffCase {
                spp: 3,
                planar: true,
                rows: 25,
                photometric: 2,
                prec: 16,
                little_endian: false,
                ..base
            },
            J2kTiffCase {
                tile: Some((32, 32)),
                origin: (3, 5),
                ..base
            },
            J2kTiffCase {
                tile: Some((48, 16)),
                spp: 3,
                photometric: 2,
                irreversible: true,
                ..base
            },
            J2kTiffCase {
                tile: Some((16, 32)),
                spp: 3,
                planar: true,
                photometric: 2,
                prec: 12,
                little_endian: false,
                ..base
            },
            J2kTiffCase {
                tile: Some((65, 67)),
                prec: 16,
                signed: true,
                ..base
            },
            J2kTiffCase {
                photometric: 0,
                origin: (3, 5),
                ..base
            },
            J2kTiffCase {
                photometric: 3,
                rows: 18,
                ..base
            },
        ];
        let mut seed = 0x9e37_79b9_u32;
        let mut next = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n.max(1)
        };
        let dir = tempfile::tempdir().unwrap();
        for (index, case) in cases.into_iter().enumerate() {
            let (tiff, levels) = j2k_tiff_case(case);
            let path = dir.path().join(format!("window-{index}.tif"));
            fs::write(&path, tiff).unwrap();
            let mut reader = TiffReader::new();
            reader.set_flattened_resolutions(false).unwrap();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.resolution_count(), 4, "{case:?}");
            let bps = if case.prec <= 8 { 1usize } else { 2 };
            for (level, (rw, rh, plane)) in levels.iter().enumerate() {
                reader.set_resolution(level).unwrap();
                assert_eq!(
                    (reader.metadata().size_x, reader.metadata().size_y),
                    (*rw, *rh)
                );
                let mut windows = vec![
                    (0, 0, *rw, *rh),
                    (0, 0, 1, 1),
                    (rw - 1, rh - 1, 1, 1),
                    (rw - 1, 0, 1, *rh),
                    (0, rh - 1, *rw, 1),
                ];
                for _ in 0..10 {
                    let x = next(*rw);
                    let y = next(*rh);
                    windows.push((x, y, 1 + next(rw - x), 1 + next(rh - y)));
                }
                for (x, y, w, h) in windows {
                    let mut expected = Vec::new();
                    for c in 0..case.spp as usize {
                        for row in y..y + h {
                            let start = (c * (rw * rh) as usize + (row * rw + x) as usize) * bps;
                            expected.extend_from_slice(&plane[start..start + w as usize * bps]);
                        }
                    }
                    assert_eq!(
                        reader.open_bytes_region(0, x, y, w, h).unwrap(),
                        expected,
                        "{case:?} level {level} window ({x},{y},{w},{h})"
                    );
                }
            }
        }
    }

    #[test]
    fn jpeg2000_tiff_preserves_unpacked_twelve_bit_words() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("twelve.tif");
        let component =
            openjp2::ImageComponent::new(65, 67, 12, false, vec![0xabc; 65 * 67]).unwrap();
        let image =
            openjp2::Image::new(65, 67, openjp2::ColorSpace::Unknown, vec![component]).unwrap();
        let bytes = openjp2::Encoder::new()
            .resolutions(4)
            .encode(&image)
            .unwrap();
        let mut tiff = synthetic_jpeg2000_tiff(&bytes, 65, 67);
        let bits = 10 + 2 * 12 + 8;
        tiff[bits..bits + 2].copy_from_slice(&12u16.to_le_bytes());
        fs::write(&path, tiff).unwrap();
        let mut reader = TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        for level in 0..4 {
            reader.set_resolution(level).unwrap();
            let (w, h) = (reader.metadata().size_x, reader.metadata().size_y);
            assert_eq!(reader.metadata().bits_per_pixel, 12);
            assert_eq!(
                reader.open_bytes_region(0, w - 1, h - 1, 1, 1).unwrap(),
                [0xbc, 0x0a]
            );
        }
        reader.set_resolution(0).unwrap();
        let ifd = reader.ifd_mut(0).unwrap();
        let start = ifd.get_u32(tag::STRIP_OFFSETS).unwrap();
        ifd.entries
            .insert(tag::TILE_WIDTH, IfdValue::Long(vec![65]));
        ifd.entries
            .insert(tag::TILE_LENGTH, IfdValue::Long(vec![67]));
        ifd.entries
            .insert(tag::TILE_OFFSETS, IfdValue::Long(vec![start]));
        ifd.entries.insert(
            tag::TILE_BYTE_COUNTS,
            IfdValue::Long(vec![bytes.len() as u32]),
        );
        ifd.entries
            .insert(tag::PHOTOMETRIC_INTERPRETATION, IfdValue::Short(vec![0]));
        assert_eq!(
            reader.open_bytes_region(0, 63, 66, 2, 1).unwrap(),
            [0x43, 5, 0x43, 5]
        );
    }

    #[test]
    fn jpeg2000_layout_stops_at_cod_and_respects_box_boundaries() {
        let mut stream = vec![
            0xff, 0x4f, 0xff, 0x51, 0, 4, 1, 2, 0xff, 0x52, 0, 8, 0, 0, 0, 0, 0, 3,
        ];
        stream.resize(1 << 20, 0);
        for boxed in [false, true] {
            let mut payload = Vec::new();
            if boxed {
                payload.extend(256u32.to_be_bytes());
                payload.extend(b"free");
                payload.resize(256, 0);
                payload.extend(1u32.to_be_bytes());
                payload.extend(b"jp2c");
                payload.extend((16 + stream.len() as u64).to_be_bytes());
            }
            payload.extend(&stream);
            let file = synthetic_jpeg2000_tiff(&payload, 128, 128);
            let mut parser = TiffParser::new(std::io::Cursor::new(file)).unwrap();
            let mut ifd = parser.read_ifds().unwrap().remove(0);
            let mut reader = BufReader::with_capacity(64, parser.reader);
            assert_eq!(
                jpeg2000_layout_from_tiff_ifd(&mut reader, &ifd)
                    .unwrap()
                    .map(|l| l.levels),
                Some(3)
            );
            assert!(reader.get_ref().position() < 1024);
            if boxed {
                // A COD marker in a following box must not be used.
                let offset = ifd.get_u64(tag::STRIP_OFFSETS).unwrap() as usize + 256 + 8;
                reader.get_mut().get_mut()[offset..offset + 8]
                    .copy_from_slice(&24u64.to_be_bytes());
            } else {
                ifd.entries
                    .insert(tag::STRIP_BYTE_COUNTS, IfdValue::Long(vec![17]));
            }
            assert_eq!(
                jpeg2000_layout_from_tiff_ifd(&mut reader, &ifd).unwrap(),
                None
            );
        }
    }

    #[test]
    fn ndpi_marker_offsets_carry_across_multiple_wraps() {
        let bytes = synthetic_jpeg_stripped_tiff();
        let mut parser = TiffParser::new(std::io::Cursor::new(bytes)).unwrap();
        let mut ifd = parser.read_ifds().unwrap().remove(0);
        ifd.entries
            .insert(65426, IfdValue::Long(vec![1, u32::MAX, 10, u32::MAX, 5, 6]));
        let markers = TiffReader::ifd_info(&ifd, true)
            .unwrap()
            .ndpi_restart_markers
            .unwrap();
        let wrap = 1u64 << 32;
        assert_eq!(
            markers,
            [
                1,
                wrap - 1,
                wrap + 10,
                2 * wrap - 1,
                2 * wrap + 5,
                2 * wrap + 6
            ]
        );
    }

    #[test]
    fn compressed_tiff_keeps_active_companion_open_between_grid_and_tiles() {
        let path = std::env::temp_dir().join(format!("bf-tile-base-{}.tif", std::process::id()));
        let companion = path.with_extension("other.tif");
        fs::write(&path, synthetic_jpeg_stripped_tiff()).unwrap();
        fs::copy(&path, &companion).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        reader.series[0].external_planes = vec![Some(ExternalPlane {
            sub_offset: None,
            path: companion.clone(),
            ifd: 0,
        })];
        reader.tile_grid(0).unwrap();
        fs::remove_file(companion).unwrap();
        assert_eq!(
            reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap(),
            [0xff, 0xd8, 0xff, 0xd9]
        );
        reader.close().unwrap();
        assert!(reader.companion_readers.lock().unwrap().0.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn compressed_tiff_respects_stored_byte_counts_at_eof() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-compressed-end-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_jpeg_stripped_tiff()).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let ifd = &mut reader.file.as_mut().unwrap().ifds[0];
        ifd.entries.insert(
            tag::JPEG_TABLES,
            IfdValue::Undefined(vec![0xff, 0xd8, 1, 2, 0xff, 0xd9]),
        );
        assert_eq!(
            reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap(),
            [0xff, 0xd8, 1, 2, 0xff, 0xd9]
        );

        let ifd = &mut reader.file.as_mut().unwrap().ifds[0];
        ifd.entries.remove(&tag::JPEG_TABLES);
        ifd.entries.remove(&tag::ROWS_PER_STRIP);
        ifd.entries
            .insert(tag::COMPRESSION, IfdValue::Short(vec![5]));
        assert_eq!(
            reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap(),
            [0xff, 0xd8, 0xff, 0xd9]
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn ndpi_cached_grid_follows_remapped_physical_ifds() {
        // Two NDPI levels with different restart intervals. Only the
        // physical headers are needed to obtain compressed tile geometry.
        let mut header = vec![
            0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 0, 0, 0, 1, 1, 0x11, 0, 0xff, 0xdd, 0, 4, 0, 128,
            0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0,
        ];
        let scan = header.len() as u32;
        header.extend([0x3f, 0xff, 0xd0, 0x3f, 0xff, 0xd9]);
        let mut bytes = synthetic_jpeg2000_tiff(&header, 4096, 4096);
        bytes[54..56].copy_from_slice(&7u16.to_le_bytes());
        let next_offset = bytes.len() as u32;
        header[19..21].copy_from_slice(&256u16.to_be_bytes());
        bytes.extend(header);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("levels.tif");
        fs::write(&path, bytes).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let first = reader.ifd_mut(0).unwrap();
        first
            .entries
            .insert(65426, IfdValue::Long(vec![scan, scan + 3]));
        let mut second = first.clone();
        second
            .entries
            .insert(tag::STRIP_OFFSETS, IfdValue::Long(vec![next_offset]));
        reader.file.as_mut().unwrap().ifds.push(second);

        assert_eq!(reader.tile_grid(0).unwrap().columns, 4);
        reader.series_list_mut()[0].ifd_indices[0] = 1;
        assert_eq!(reader.tile_grid(0).unwrap().columns, 2);
        let mut replacement = reader.series_list().to_vec();
        replacement[0].ifd_indices[0] = 0;
        reader.replace_series(replacement);
        assert_eq!(reader.tile_grid(0).unwrap().columns, 4);
    }

    #[test]
    fn jpeg_12bit_tiff_strips_are_already_unpacked_in_both_byte_orders() {
        for restart in [false, true] {
            // Four zero-DC 12-bit SOF1 blocks decode to 2048 per sample.
            let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
            jpeg.extend([1; 64]);
            jpeg.extend([0xff, 0xc1, 0, 11, 12, 0, 16, 0, 16, 1, 1, 0x11, 0]);
            jpeg.extend([0xff, 0xc4, 0, 38, 0, 1]);
            jpeg.extend([0; 16]);
            jpeg.extend([0x10, 1]);
            jpeg.extend([0; 16]);
            if restart {
                jpeg.extend([0xff, 0xdd, 0, 4, 0, 1]);
            }
            jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
            if restart {
                jpeg.extend([0x3f, 0xff, 0xd0, 0x3f, 0xff, 0xd1, 0x3f, 0xff, 0xd2, 0x3f]);
            } else {
                jpeg.push(0);
            }
            jpeg.extend([0xff, 0xd9]);
            let mut bytes = synthetic_jpeg2000_tiff(&jpeg, 16, 16);
            bytes[42..44].copy_from_slice(&12u16.to_le_bytes());
            bytes[54..56].copy_from_slice(&7u16.to_le_bytes());
            for little in [true, false] {
                if !little {
                    bytes[..2].copy_from_slice(b"MM");
                    bytes[2..4].reverse();
                    bytes[4..8].reverse();
                    bytes[8..10].reverse();
                    for entry in bytes[10..130].as_chunks_mut::<12>().0 {
                        let short = entry[2] == 3;
                        entry[..2].reverse();
                        entry[2..4].reverse();
                        entry[4..8].reverse();
                        if short {
                            entry[8..10].reverse();
                        } else {
                            entry[8..12].reverse();
                        }
                    }
                }
                let mut reader = TiffReader::new();
                reader
                    .set_id_from_bytes(Path::new("jpeg12.tif"), bytes.clone())
                    .unwrap();
                let sample = if little { [0, 8] } else { [8, 0] };
                assert_eq!(
                    reader.open_bytes_region(0, 9, 8, 3, 5).unwrap(),
                    sample.repeat(15)
                );
                assert_eq!(reader.open_bytes(0).unwrap(), sample.repeat(256));

                // Reinterpret the same physical JPEG as a single tile.
                // Both paths must agree on storage width and sign extension.
                for tiled in [false, true] {
                    let entries = &mut reader.ifd_mut(0).unwrap().entries;
                    if tiled {
                        let offset = entries.remove(&tag::STRIP_OFFSETS).unwrap();
                        let count = entries.remove(&tag::STRIP_BYTE_COUNTS).unwrap();
                        entries.remove(&tag::ROWS_PER_STRIP);
                        entries.insert(tag::TILE_OFFSETS, offset);
                        entries.insert(tag::TILE_BYTE_COUNTS, count);
                        entries.insert(tag::TILE_WIDTH, IfdValue::Long(vec![16]));
                        entries.insert(tag::TILE_LENGTH, IfdValue::Long(vec![16]));
                    }
                    entries.insert(tag::SAMPLE_FORMAT, IfdValue::Short(vec![2]));
                    entries.insert(tag::PHOTOMETRIC_INTERPRETATION, IfdValue::Short(vec![1]));
                    let negative = if little { [0, 0xf8] } else { [0xf8, 0] };
                    assert_eq!(
                        reader.open_bytes_region(0, 7, 7, 2, 2).unwrap(),
                        negative.repeat(4)
                    );
                    assert_eq!(reader.open_bytes(0).unwrap(), negative.repeat(256));

                    // WhiteIsZero inverts the 12 significant bits: 0x800 → 0x7ff.
                    reader
                        .ifd_mut(0)
                        .unwrap()
                        .entries
                        .insert(tag::PHOTOMETRIC_INTERPRETATION, IfdValue::Short(vec![0]));
                    let positive = if little { [0xff, 7] } else { [7, 0xff] };
                    assert_eq!(reader.open_bytes_region(0, 9, 9, 1, 1).unwrap(), positive);
                }
            }
        }
    }

    #[test]
    fn stripped_jpeg_reuses_index_and_inverts_cropped_white_is_zero() {
        // Four 8x8 grayscale MCUs in two rows, one MCU per restart interval.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
        jpeg.extend([1; 64]);
        jpeg.extend([0xff, 0xc0, 0, 11, 8, 0, 16, 0, 16, 1, 1, 0x11, 0]);
        jpeg.extend([0xff, 0xc4, 0, 38, 0, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0x10, 1]);
        jpeg.extend([0; 16]);
        jpeg.extend([0xff, 0xdd, 0, 4, 0, 1]);
        jpeg.extend([0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
        jpeg.extend([
            0x3f, 0xff, 0xd0, 0x3f, 0xff, 0xd1, 0x3f, 0xff, 0xd2, 0x3f, 0xff, 0xd9,
        ]);
        let mut bytes = synthetic_jpeg2000_tiff(&jpeg, 16, 16);
        // Keep the fixture's single grayscale strip, changing compression
        // and photometric interpretation only.
        bytes[54..56].copy_from_slice(&7u16.to_le_bytes());
        bytes[66..68].copy_from_slice(&0u16.to_le_bytes());
        let mut reader = TiffReader::new();
        reader
            .set_id_from_bytes(Path::new("restart.tif"), bytes.clone())
            .unwrap();
        assert_eq!(reader.open_bytes_region(0, 10, 9, 3, 5).unwrap(), [127; 15]);
        let layout = reader.physical_layout(0).unwrap();
        let index = layout.jpeg_index.get().unwrap().as_ref().unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 3).unwrap(), [127; 6]);
        let again = reader.physical_layout(0).unwrap();
        assert!(Arc::ptr_eq(
            index,
            again.jpeg_index.get().unwrap().as_ref().unwrap()
        ));

        // A BYTE table carries the same JPEG data as UNDEFINED. The
        // abbreviated strip begins at SOF, with its own physical offsets.
        let mut abbreviated = synthetic_jpeg2000_tiff(&jpeg[71..], 16, 16);
        abbreviated[54..56].copy_from_slice(&7u16.to_le_bytes());
        reader
            .set_id_from_bytes(Path::new("tables.tif"), abbreviated)
            .unwrap();
        let mut tables = jpeg[..71].to_vec();
        tables.extend([0xff, 0xd9]);
        reader
            .ifd_mut(0)
            .unwrap()
            .entries
            .insert(tag::JPEG_TABLES, IfdValue::Byte(tables));
        assert_eq!(reader.open_bytes_region(0, 11, 11, 2, 1).unwrap(), [128; 2]);
        let changed = reader.physical_layout(0).unwrap();
        assert!(!Arc::ptr_eq(
            index,
            changed.jpeg_index.get().unwrap().as_ref().unwrap()
        ));

        // Replace the default planar configuration tag with Predictor=2.
        // Undifferencing 128s gives 128, 0, ... before inversion.
        bytes[118..120].copy_from_slice(&tag::PREDICTOR.to_le_bytes());
        bytes[126..128].copy_from_slice(&2u16.to_le_bytes());
        reader
            .set_id_from_bytes(Path::new("predicted.tif"), bytes)
            .unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 9, 8, 3, 1).unwrap(),
            [255, 127, 255]
        );
    }

    #[test]
    fn compressed_api_returns_jpeg_strip_bytes_from_wrapped_tiffs() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let data = synthetic_jpeg_stripped_tiff();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&data).unwrap();
        let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        bz.write_all(&data).unwrap();
        for (suffix, bytes) in [("gz", gz.finish().unwrap()), ("BZ2", bz.finish().unwrap())] {
            let path = dir.path().join(format!("preview.tif.{suffix}"));
            fs::write(&path, bytes).unwrap();
            let mut reader = TiffReader::new();
            reader.set_id(&path).unwrap();
            reader
                .file
                .as_mut()
                .unwrap()
                .parser
                .reader
                .rewind()
                .unwrap();
            let tile = reader.read_compressed_tile(0, 0, 0, 0, &[]).unwrap();
            assert_eq!(tile.mode, CompressedTileMode::OriginalBytes);
            assert_eq!(tile.bytes, CompressedBytes::Owned(data[134..138].to_vec()));
            let stream = &mut reader.file.as_mut().unwrap().parser.reader;
            assert_eq!(stream.stream_position().unwrap(), 138);
            stream.rewind().unwrap();
            let tables = vec![0xff, 0xd8, 0xff, 0xfe, 0, 2, 0xff, 0xd9];
            reader
                .ifd_mut(0)
                .unwrap()
                .entries
                .insert(tag::JPEG_TABLES, IfdValue::Undefined(tables.clone()));
            let tile = reader.read_compressed_tile(0, 0, 0, 0, &[]).unwrap();
            assert_eq!(tile.mode, CompressedTileMode::DerivedLosslessJpeg);
            assert_eq!(tile.bytes, CompressedBytes::Owned(tables));
            let stream = &mut reader.file.as_mut().unwrap().parser.reader;
            assert_eq!(stream.stream_position().unwrap(), 138);
        }
    }

    #[test]
    fn compressed_api_never_exposes_only_red_for_planar_rgb() {
        use image::{codecs::jpeg::JpegEncoder, ColorType};

        let mut data = synthetic_jpeg_stripped_tiff();
        data.truncate(134);
        // Store a separate JPEG for each sample of this 2x2 RGB image.
        for entry in data[10..130].as_chunks_mut::<12>().0 {
            let offset = match u16::from_le_bytes([entry[0], entry[1]]) {
                tag::PLANAR_CONFIGURATION => {
                    entry[8..10].copy_from_slice(&2u16.to_le_bytes());
                    continue;
                }
                tag::STRIP_OFFSETS => 134u32,
                tag::STRIP_BYTE_COUNTS => 146u32,
                _ => continue,
            };
            entry[4..8].copy_from_slice(&3u32.to_le_bytes());
            entry[8..12].copy_from_slice(&offset.to_le_bytes());
        }
        data.resize(158, 0);
        for (i, value) in [16, 96, 224].into_iter().enumerate() {
            let start = data.len();
            JpegEncoder::new_with_quality(&mut data, 100)
                .encode(&[value; 4], 2, 2, ColorType::L8.into())
                .unwrap();
            let size = (data.len() - start) as u32;
            let pos = 134 + 4 * i;
            data[pos..pos + 4].copy_from_slice(&(start as u32).to_le_bytes());
            data[pos + 12..pos + 16].copy_from_slice(&size.to_le_bytes());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("planar.tif");
        fs::write(&path, data).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap().len(), 12);
        assert!(matches!(
            reader.compressed_level_info(0, 0).unwrap(),
            CompressedExtractionSupport::NotSupported { .. }
        ));
        assert!(reader.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
        assert!(reader.open_compressed_bytes(0, 0, 0).is_err());
    }

    #[test]
    fn compressed_strip_grid_ignores_padding_and_clamps_single_strip_height() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("padded.tif");
        fs::write(&path, synthetic_jpeg_stripped_tiff()).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let entries = &mut reader.ifd_mut(0).unwrap().entries;
        entries.insert(tag::STRIP_OFFSETS, IfdValue::Long(vec![134, 134]));
        entries.insert(tag::STRIP_BYTE_COUNTS, IfdValue::Long(vec![4, 4]));
        entries.insert(tag::ROWS_PER_STRIP, IfdValue::Long(vec![u32::MAX]));
        let CompressedExtractionSupport::Supported(info) =
            reader.compressed_level_info(0, 0).unwrap()
        else {
            panic!("expected JPEG strip support");
        };
        assert_eq!((info.tile_height, info.tiles_down), (2, 1));
        assert_eq!(reader.tile_grid(0).unwrap().rows, 1);
        let tile = reader.read_compressed_tile(0, 0, 0, 0, &[]).unwrap();
        assert_eq!((tile.height, tile.nominal_tile_height), (2, 2));
        assert!(reader.read_compressed_tile(0, 0, 0, 1, &[]).is_err());
    }

    #[test]
    fn compressed_tiff_rejects_missing_ranges_and_table_only_tiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.tif");
        fs::write(&path, synthetic_jpeg_stripped_tiff()).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        for (offset, length) in [(134, 5), (0, 4), (0, 0)] {
            let entries = &mut reader.ifd_mut(0).unwrap().entries;
            entries.insert(tag::STRIP_OFFSETS, IfdValue::Long(vec![offset]));
            entries.insert(tag::STRIP_BYTE_COUNTS, IfdValue::Long(vec![length]));
            assert!(reader.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
        }
        reader.ifd_mut(0).unwrap().entries.insert(
            tag::JPEG_TABLES,
            IfdValue::Undefined(vec![0xff, 0xd8, 0xff, 0xd9]),
        );
        assert!(reader.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
        assert!(reader.open_compressed_bytes(0, 0, 0).unwrap().is_none());
        assert_eq!(reader.open_bytes(0).unwrap(), [0; 12]);
    }

    #[test]
    fn compressed_api_exposes_jpeg_strip_file_range() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-compressed-strip-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_jpeg_stripped_tiff()).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();

        let bounds = reader.tile_bounding_box(0, 0, 0).unwrap();
        assert_eq!((bounds.width, bounds.height), (2, 2));
        let raw = reader.open_compressed_bytes(0, 0, 0).unwrap().unwrap();
        assert!(raw.starts_with(&[0xff, 0xd8]));
        assert!(reader.open_compressed_bytes(0, 1, 0).is_err());
        let support = reader.compressed_level_info(0, 0).unwrap();
        let info = match support {
            CompressedExtractionSupport::Supported(info) => info,
            CompressedExtractionSupport::NotSupported { reason } => {
                panic!("expected compressed extraction support: {reason}")
            }
        };
        assert_eq!(info.plane_index, 0);
        assert_eq!(info.level, 0);
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 2);
        assert_eq!(info.tile_width, 2);
        assert_eq!(info.tile_height, 2);
        assert_eq!(info.tiles_across, 1);
        assert_eq!(info.tiles_down, 1);
        assert_eq!(info.modes, vec![CompressedTileMode::OriginalBytes]);

        let tile = reader.read_compressed_tile(0, 0, 0, 0, &[]).unwrap();
        assert_eq!(tile.width, 2);
        assert_eq!(tile.height, 2);
        assert_eq!(tile.codec, info.codec);
        assert_eq!(tile.mode, CompressedTileMode::OriginalBytes);
        match tile.bytes {
            CompressedBytes::FileRange {
                path: range_path,
                offset,
                length,
            } => {
                assert_eq!(range_path, path);
                assert_eq!(offset, 134);
                assert_eq!(length, 4);
            }
            other => panic!("expected file range, got {other:?}"),
        }

        let _ = fs::remove_file(path);
    }

    #[test]
    fn rgb_photometric_jpeg_follows_jfif_and_component_id_markers() {
        use image::{codecs::jpeg::JpegEncoder, ColorType};

        // Photometric RGB with a JFIF (YCbCr, ids 1/2/3) strip, as written by
        // tools that embed standalone JPEG files: Java's ImageIO converts.
        let mut jfif = Vec::new();
        JpegEncoder::new_with_quality(&mut jfif, 100)
            .encode(&[200, 30, 40].repeat(64), 8, 8, ColorType::Rgb8.into())
            .unwrap();
        assert_eq!(&jfif[2..4], &[0xff, 0xe0]);
        let app0_len = u16::from_be_bytes([jfif[4], jfif[5]]) as usize;
        let mut ids_only = jfif[..2].to_vec();
        ids_only.extend_from_slice(&jfif[4 + app0_len..]);

        let dir = tempfile::tempdir().unwrap();
        for (name, compressed) in [("jfif", jfif), ("ids123", ids_only)] {
            let entry_count = 10u16;
            let pixel_offset = 8 + 2 + u32::from(entry_count) * 12 + 4;
            let mut data = Vec::new();
            data.extend_from_slice(b"II");
            push_u16_le(&mut data, 42);
            push_u32_le(&mut data, 8);
            push_u16_le(&mut data, entry_count);
            push_ifd_long(&mut data, tag::IMAGE_WIDTH, 8);
            push_ifd_long(&mut data, tag::IMAGE_LENGTH, 8);
            push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
            push_ifd_short(&mut data, tag::COMPRESSION, 7);
            push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 2);
            push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
            push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 3);
            push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 8);
            push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, compressed.len() as u32);
            push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
            push_u32_le(&mut data, 0);
            data.extend_from_slice(&compressed);
            let path = dir.path().join(format!("{name}.tif"));
            fs::write(&path, data).unwrap();

            let mut reader = TiffReader::new();
            reader.set_id(&path).unwrap();
            let plane = reader.open_bytes(0).unwrap();
            let pixel = if reader.metadata().is_interleaved {
                [plane[0], plane[1], plane[2]]
            } else {
                [plane[0], plane[64], plane[128]]
            };
            for (got, want) in pixel.iter().zip([200i32, 30, 40]) {
                assert!((*got as i32 - want).abs() <= 3, "{name}: {pixel:?}");
            }
        }
    }

    #[test]
    fn flattened_compressed_level_zero_uses_selected_subifd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.tif");
        let mut bytes = synthetic_jpeg_stripped_tiff();
        let reduced_offset = bytes.len() as u32;
        bytes.extend([0xff, 0xd8, 0xff, 0xd9]);
        fs::write(&path, bytes).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        // Model a vendor wrapper grouping a second strip as a pyramid level.
        let mut reduced = reader.ifd(0).unwrap().clone();
        for (tag, value) in [
            (tag::IMAGE_WIDTH, 1),
            (tag::IMAGE_LENGTH, 1),
            (tag::ROWS_PER_STRIP, 1),
            (tag::STRIP_OFFSETS, reduced_offset),
        ] {
            reduced.entries.insert(tag, IfdValue::Long(vec![value]));
        }
        reader.file.as_mut().unwrap().ifds.push(reduced);
        reader.series[0].sub_resolutions.push(vec![1]);
        reader.set_series(1).unwrap();
        reader.set_resolution(0).unwrap();
        assert_eq!(reader.series(), 1);
        let CompressedExtractionSupport::Supported(info) =
            reader.compressed_level_info(0, 0).unwrap()
        else {
            panic!("expected compressed sublevel");
        };
        assert_eq!((info.level, info.width, info.height), (0, 1, 1));
        let tile = reader.read_compressed_tile(0, 0, 0, 0, &[]).unwrap();
        assert!(
            matches!(tile.bytes, CompressedBytes::FileRange { offset, .. } if offset == u64::from(reduced_offset))
        );
        assert!(reader.read_compressed_tile(0, 1, 0, 0, &[]).is_err());
    }

    #[test]
    fn jpeg2000_compressed_tiff_synthesizes_internal_resolutions_like_java() {
        let jp2_path = std::env::temp_dir().join(format!(
            "bioformats-rs-tiff-j2k-src-{}.jp2",
            std::process::id()
        ));
        let tiff_path =
            std::env::temp_dir().join(format!("bioformats-rs-tiff-j2k-{}.tif", std::process::id()));

        let meta = ImageMetadata {
            size_x: 8,
            size_y: 8,
            size_z: 1,
            size_c: 1,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            image_count: 1,
            dimension_order: DimensionOrder::XYCZT,
            ..ImageMetadata::default()
        };
        let plane: Vec<u8> = (0..64).map(|v| v as u8).collect();
        let mut writer = crate::formats::misc::Jpeg2000Writer::new();
        writer.set_metadata(&meta).unwrap();
        writer.set_id(&jp2_path).unwrap();
        writer.save_bytes(0, &plane).unwrap();
        writer.close().unwrap();

        let jp2 = fs::read(&jp2_path).unwrap();
        fs::write(&tiff_path, synthetic_jpeg2000_tiff(&jp2, 8, 8)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&tiff_path).unwrap();
        assert!(reader.resolution_count() > 1);
        assert_eq!(
            reader.metadata().resolution_count as usize,
            reader.resolution_count()
        );
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (8, 8));
        assert_eq!(reader.open_bytes(0).unwrap().len(), 64);

        reader.set_resolution(1).unwrap();
        assert_eq!((reader.metadata().size_x, reader.metadata().size_y), (4, 4));
        assert_eq!(reader.open_bytes(0).unwrap().len(), 16);
        assert!(reader.tile_grid(0).is_err());
        assert!(reader.open_compressed_bytes(0, 0, 0).is_err());
        assert!(matches!(
            reader.compressed_level_info(0, 1).unwrap(),
            CompressedExtractionSupport::NotSupported { .. }
        ));
        assert!(reader.read_compressed_tile(0, 1, 0, 0, &[]).is_err());

        // A flattened sublevel still reports logical level 0. Selecting
        // it must not jump to the full-size image or expose its codestream.
        let mut flat = TiffReader::new();
        flat.set_id(&tiff_path).unwrap();
        flat.set_series(1).unwrap();
        assert_eq!(
            (flat.series(), flat.resolution(), flat.resolution_count()),
            (1, 0, 1)
        );
        flat.set_resolution(0).unwrap();
        assert!(flat.set_resolution(1).is_err());
        assert_eq!(
            (
                flat.series(),
                flat.metadata().size_x,
                flat.metadata().size_y
            ),
            (1, 4, 4)
        );
        assert_eq!(flat.open_bytes(0).unwrap(), reader.open_bytes(0).unwrap());
        assert!(matches!(
            flat.compressed_level_info(0, 0).unwrap(),
            CompressedExtractionSupport::NotSupported { reason } if reason.contains("Synthetic JPEG 2000")
        ));
        assert!(flat.read_compressed_tile(0, 0, 0, 0, &[]).is_err());
        assert!(flat.compressed_level_info(0, 1).is_err());
        flat.set_series(0).unwrap();
        flat.series[0].sub_resolutions.clear();
        flat.series[0].plane_ifd_indices = vec![None, Some(0)];
        flat.synthesize_jpeg2000_sub_ifds().unwrap();
        assert!(flat.series[0].sub_resolutions.is_empty());
        flat.series[0].plane_ifd_indices = vec![Some(0), Some(0)];
        let alias = flat.series[0].clone();
        flat.series.push(alias);
        let before = flat.file.as_ref().unwrap().ifds.len();
        flat.synthesize_jpeg2000_sub_ifds().unwrap();
        let levels = &flat.series[0].sub_resolutions;
        assert!(!levels.is_empty());
        assert_eq!(
            flat.file.as_ref().unwrap().ifds.len(),
            before + levels.len()
        );
        assert_eq!(levels, &flat.series.last().unwrap().sub_resolutions);
        assert!(levels
            .iter()
            .all(|level| level.len() == 2 && level[0] == level[1]));

        // Two 9-row codestreams reduce to 5+5 rows, one 18-row
        // codestream reduces to 9. Neither plane may be cropped or padded.
        let mut single = flat.ifd(0).unwrap().clone();
        single
            .entries
            .insert(tag::IMAGE_LENGTH, IfdValue::Long(vec![18]));
        single
            .entries
            .insert(tag::ROWS_PER_STRIP, IfdValue::Long(vec![18]));
        let mut double = single.clone();
        double
            .entries
            .insert(tag::ROWS_PER_STRIP, IfdValue::Long(vec![9]));
        let before = flat.file.as_ref().unwrap().ifds.len();
        flat.file.as_mut().unwrap().ifds.extend([single, double]);
        flat.series[0].plane_ifd_indices = vec![Some(before), Some(before + 1)];
        flat.series[0].sub_resolutions.clear();
        flat.synthesize_jpeg2000_sub_ifds().unwrap();
        assert_eq!(flat.file.as_ref().unwrap().ifds.len(), before + 2);
        assert!(flat.series[0].sub_resolutions.is_empty());
        // Even when both pages already have levels from other images,
        // their shared logical stack must still pass the grid check.
        let stack = flat.series[0].clone();
        flat.series[0].plane_ifd_indices = vec![Some(before)];
        let second = flat.series.last_mut().unwrap();
        second.sub_resolutions.clear();
        second.plane_ifd_indices = vec![Some(before + 1)];
        flat.series.push(stack);
        flat.synthesize_jpeg2000_sub_ifds().unwrap();
        assert!(flat.series.last().unwrap().sub_resolutions.is_empty());
        flat.close().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mixed = dir.path().join("mixed.tif");
        let page = |pixels| TinyIfdSpec {
            width: 8,
            height: 8,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels,
        };
        let mut bytes = synthetic_tiff_chain(&[page(jp2.clone()), page(plane.clone())]);
        // Only the first page is JPEG 2000. Both share the same dimensions.
        let compression = 10 + 3 * 12 + 8;
        bytes[compression..compression + 2].copy_from_slice(&33003u16.to_le_bytes());
        fs::write(&mixed, bytes).unwrap();
        flat.set_id(&mixed).unwrap();
        assert_eq!(flat.series_count(), 1);
        assert_eq!(flat.open_bytes(1).unwrap(), plane);
        flat.close().unwrap();

        // Each strip contains its own complete 8x8 codestream. The two
        // independently reduced strips must both contribute four rows.
        let striped = dir.path().join("striped.tif");
        let mut bytes = synthetic_jpeg2000_tiff(&jp2, 8, 16);
        let offset = (bytes.len() - jp2.len()) as u32;
        let count = jp2.len() as u32;
        bytes.extend_from_slice(&jp2);
        for (entry, values) in [(5, [offset, offset + count]), (8, [count, count])] {
            let pos = 10 + entry * 12;
            let array = bytes.len() as u32;
            bytes[pos + 4..pos + 8].copy_from_slice(&2u32.to_le_bytes());
            bytes[pos + 8..pos + 12].copy_from_slice(&array.to_le_bytes());
            bytes.extend(values.into_iter().flat_map(u32::to_le_bytes));
        }
        let rows = 10 + 7 * 12 + 8;
        bytes[rows..rows + 4].copy_from_slice(&8u32.to_le_bytes());
        fs::write(&striped, bytes).unwrap();
        flat.set_id(&striped).unwrap();
        flat.set_series(1).unwrap();
        let expected = reader.open_bytes(0).unwrap().repeat(2);
        assert_eq!(flat.open_bytes(0).unwrap(), expected);
        assert_eq!(
            flat.open_bytes_region(0, 0, 3, 4, 2).unwrap(),
            expected[12..20]
        );
        flat.close().unwrap();

        // Reusing the reader must not accidentally mask physical IFDs.
        let other_path = tiff_path.with_extension("physical.tif");
        fs::write(&other_path, synthetic_jpeg_stripped_tiff()).unwrap();
        reader.set_id(&other_path).unwrap();
        assert!(reader.synthetic_jpeg2000_ifds.is_empty());
        assert!(reader.tile_grid(0).is_ok());
        fs::remove_file(other_path).unwrap();
        let _ = fs::remove_file(jp2_path);
        let _ = fs::remove_file(tiff_path);
    }

    #[test]
    fn implicit_ome_ranges_respect_only_already_confirmed_planes() {
        let xml = r#"<OME><Image><Pixels DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="4" SizeT="1">
            <TiffData FirstC="0" IFD="0"/>
            <TiffData FirstC="1" IFD="7" PlaneCount="1"/>
          </Pixels></Image></OME>"#;
        let mut image = parse_ome_tiff_images(xml).remove(0);
        let path = PathBuf::from("other.tif");
        // A later explicit record replaces C1 alone, leaving C2 and C3 intact.
        let (local, external) = build_ome_plane_maps(&image, 8, &[Some(&path), None]).unwrap();
        assert_eq!(local, [None, Some(7), None, None]);
        assert_eq!(external[2].as_ref().unwrap().ifd, 2);
        assert_eq!(external[3].as_ref().unwrap().ifd, 3);

        // A later implicit record replaces C1 but cannot overwrite C2
        // and C3, which were confirmed by the preceding explicit range.
        image.tiff_data[0].plane_count = Some(4);
        image.tiff_data[1].plane_count = None;
        let (local, external) = build_ome_plane_maps(&image, 8, &[None, Some(&path)]).unwrap();
        assert_eq!(local, [Some(0), None, Some(2), Some(3)]);
        assert_eq!(external[1].as_ref().unwrap().ifd, 7);

        // Adjacent implicit records in reverse order preserve both starts.
        image.tiff_data[0].plane_count = None;
        image.tiff_data.swap(0, 1);
        let (local, external) = build_ome_plane_maps(&image, 8, &[Some(&path), None]).unwrap();
        assert_eq!(local, [Some(0), None, None, None]);
        assert_eq!(external[3].as_ref().unwrap().ifd, 9);
    }

    #[test]
    fn ome_plane_map_replaces_the_whole_binding_and_does_not_wrap_ifds() {
        let xml = r#"<OME><Image ID="Image:0">
          <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="2" SizeT="1">
            <TiffData IFD="0" FirstC="0" PlaneCount="2"/>
            <TiffData IFD="0" FirstC="1" PlaneCount="1"/>
          </Pixels></Image></OME>"#;
        let mut image = parse_ome_tiff_images(xml).remove(0);
        let path = PathBuf::from("other.tif");
        let (local, external) = build_ome_plane_maps(&image, 2, &[Some(&path), None]).unwrap();
        assert_eq!(local, [None, Some(0)]);
        assert_eq!(external[0].as_ref().unwrap().ifd, 0);
        assert!(external[1].is_none());
        let (local, external) = build_ome_plane_maps(&image, 2, &[None, Some(&path)]).unwrap();
        assert_eq!(local, [Some(0), None]);
        assert!(external[0].is_none());
        assert_eq!(external[1].as_ref().unwrap().ifd, 0);

        image.tiff_data.truncate(1);
        image.tiff_data[0].ifd = usize::MAX;
        let (local, external) = build_ome_plane_maps(&image, 2, &[Some(&path)]).unwrap();
        assert_eq!(local, [None, None]);
        assert_eq!(external[0].as_ref().unwrap().ifd, usize::MAX);
        assert!(external[1].is_none());
    }

    #[test]
    fn ome_tiff_plane_map_accepts_one_indexed_tiffdata_coordinates() {
        let image = OmeTiffImage {
            xml_index: 0,
            size_x: 1,
            size_y: 1,
            size_z: 1,
            size_c: 2,
            effective_c: 2,
            size_t: 1,
            pixel_type: PixelType::Uint8,
            bits_per_pixel: 8,
            samples_per_pixel: 1,
            dimension_order: DimensionOrder::XYZCT,
            tiff_data: vec![
                OmeTiffData {
                    ifd: 0,
                    plane_count: Some(1),
                    first_z: 1,
                    first_c: 1,
                    first_t: 1,
                    filename: None,
                    uuid: None,
                },
                OmeTiffData {
                    ifd: 1,
                    plane_count: Some(1),
                    first_z: 1,
                    first_c: 2,
                    first_t: 1,
                    filename: None,
                    uuid: None,
                },
            ],
        };

        let companions = vec![None, None];
        let (map, external) = build_ome_plane_maps(&image, 2, &companions).unwrap();
        assert_eq!(map, vec![Some(0), Some(1)]);
        assert!(external.is_empty());
    }

    fn synthetic_nikon_compressed_tiff() -> Vec<u8> {
        let maker_note = synthetic_nikon_maker_note();
        let main_ifd_offset = 8u32;
        let main_entry_count = 10u16;
        let main_ifd_bytes = 2 + main_entry_count as u32 * 12 + 4;
        let exif_ifd_offset = main_ifd_offset + main_ifd_bytes;
        let exif_ifd_bytes = 2 + 12 + 4;
        let maker_note_offset = exif_ifd_offset + exif_ifd_bytes;
        let compressed = [1u8, 2, 3];
        let strip_offset = maker_note_offset + maker_note.len() as u32;

        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, main_ifd_offset);

        push_u16_le(&mut data, main_entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 17);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 23);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 12);
        push_ifd_short(&mut data, tag::COMPRESSION, 34713);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, strip_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 23);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, compressed.len() as u32);
        push_ifd_long(
            &mut data,
            super::super::nikon::EXIF_IFD_TAG,
            exif_ifd_offset,
        );
        push_u32_le(&mut data, 0);

        push_u16_le(&mut data, 1);
        push_ifd_undefined(
            &mut data,
            super::super::nikon::EXIF_MAKER_NOTE_TAG,
            &maker_note,
            maker_note_offset,
        );
        push_u32_le(&mut data, 0);

        data.extend_from_slice(&maker_note);
        data.extend_from_slice(&compressed);
        data
    }

    fn synthetic_nikon_compressed_sub_ifd_tiff() -> Vec<u8> {
        let maker_note = synthetic_nikon_maker_note();
        let main_ifd_offset = 8u32;
        let main_entry_count = 11u16;
        let main_ifd_bytes = 2 + main_entry_count as u32 * 12 + 4;
        let exif_ifd_offset = main_ifd_offset + main_ifd_bytes;
        let exif_ifd_bytes = 2 + 12 + 4;
        let maker_note_offset = exif_ifd_offset + exif_ifd_bytes;
        let sub_ifd_offset = maker_note_offset + maker_note.len() as u32;
        let sub_entry_count = 9u16;
        let sub_ifd_bytes = 2 + sub_entry_count as u32 * 12 + 4;
        let compressed = [1u8, 2, 3];
        let compressed_offset = sub_ifd_offset + sub_ifd_bytes;
        let preview = [9u8, 8, 7, 6];
        let preview_offset = compressed_offset + compressed.len() as u32;

        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, main_ifd_offset);

        push_u16_le(&mut data, main_entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 2);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 2);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, preview_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 2);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, preview.len() as u32);
        push_ifd_long(
            &mut data,
            super::super::nikon::EXIF_IFD_TAG,
            exif_ifd_offset,
        );
        push_ifd_long(&mut data, tag::SUB_IFD, sub_ifd_offset);
        push_u32_le(&mut data, 0);

        push_u16_le(&mut data, 1);
        push_ifd_undefined(
            &mut data,
            super::super::nikon::EXIF_MAKER_NOTE_TAG,
            &maker_note,
            maker_note_offset,
        );
        push_u32_le(&mut data, 0);

        data.extend_from_slice(&maker_note);

        push_u16_le(&mut data, sub_entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 17);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 23);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 12);
        push_ifd_short(&mut data, tag::COMPRESSION, 34713);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, compressed_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 23);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, compressed.len() as u32);
        push_u32_le(&mut data, 0);

        data.extend_from_slice(&compressed);
        data.extend_from_slice(&preview);
        data
    }

    fn synthetic_huge_chunky_stripped_tiff() -> Vec<u8> {
        let main_ifd_offset = 8u32;
        let entry_count = 9u16;
        let ifd_bytes = 2 + entry_count as u32 * 12 + 4;
        let pixel_offset = main_ifd_offset + ifd_bytes;
        let pixels = [1u8, 2, 3, 4];

        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, main_ifd_offset);

        push_u16_le(&mut data, entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, u32::MAX);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 1);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 2);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 4);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 1);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
        push_u32_le(&mut data, 0);
        data.extend_from_slice(&pixels);
        data
    }

    #[test]
    fn stripped_reader_crops_huge_row_without_wrapping_or_allocating() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-huge-stripped-row-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_huge_chunky_stripped_tiff()).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let crop = reader.open_bytes_region(0, 0, 0, 1, 1).unwrap();

        let _ = fs::remove_file(&path);

        assert_eq!(crop, vec![1, 2, 3, 4]);
    }

    #[test]
    fn nikon_34713_reader_routes_parsed_maker_note_options_to_decoder() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-nikon-34713-route-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_nikon_compressed_tiff()).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        let bytes = reader
            .open_bytes(0)
            .expect("Nikon decoder should mirror Bio-Formats EOF bit padding");

        let _ = fs::remove_file(&path);

        assert!(!bytes.is_empty());
    }

    #[test]
    fn nikon_34713_sub_ifd_is_exposed_as_raw_series_before_decoder() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-nikon-34713-sub-ifd-route-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_nikon_compressed_sub_ifd_tiff()).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let count = reader.series_count();
        reader.add_nikon_raw_sub_ifd_series().unwrap();
        assert_eq!(reader.series_count(), count);

        let mut raw_series = None;
        for series in 0..reader.series_count() {
            reader.set_series(series).unwrap();
            let meta = reader.metadata();
            if meta.size_x == 17 && meta.size_y == 23 && meta.bits_per_pixel == 12 {
                raw_series = Some(series);
                break;
            }
        }
        let series = raw_series.expect("Nikon compression 34713 SubIFD should be a RAW series");
        reader.set_series(series).unwrap();
        let bytes = reader
            .open_bytes(0)
            .expect("Nikon decoder should mirror Bio-Formats EOF bit padding");

        let _ = fs::remove_file(&path);

        assert!(!bytes.is_empty());
    }

    fn push_ifd_rational(data: &mut Vec<u8>, tag: u16, count: u32, value_offset: u32) {
        push_u16_le(data, tag);
        push_u16_le(data, 5); // RATIONAL
        push_u32_le(data, count);
        push_u32_le(data, value_offset);
    }

    fn push_ifd_ascii(data: &mut Vec<u8>, tag: u16, count: u32, value_offset: u32) {
        push_u16_le(data, tag);
        push_u16_le(data, 2); // ASCII
        push_u32_le(data, count);
        push_u32_le(data, value_offset);
    }

    fn push_ifd_short_array(data: &mut Vec<u8>, tag: u16, count: u32, value_offset: u32) {
        push_u16_le(data, tag);
        push_u16_le(data, 3); // SHORT
        push_u32_le(data, count);
        push_u32_le(data, value_offset);
    }

    struct TinyIfdSpec<'a> {
        width: u32,
        height: u32,
        bits_per_sample: u16,
        samples_per_pixel: u16,
        photometric: u16,
        new_subfile_type: Option<u32>,
        description: Option<&'a str>,
        color_map: Option<Vec<u16>>,
        pixels: Vec<u8>,
    }

    fn synthetic_tiff_chain(specs: &[TinyIfdSpec<'_>]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);

        for (i, spec) in specs.iter().enumerate() {
            let entry_count = 10u16
                + u16::from(spec.new_subfile_type.is_some())
                + u16::from(spec.description.is_some())
                + u16::from(spec.color_map.is_some());
            let ifd_start = data.len() as u32;
            let after_ifd = ifd_start + 2 + u32::from(entry_count) * 12 + 4;
            let desc_len = spec.description.map(|s| s.len() as u32 + 1).unwrap_or(0);
            let desc_offset = after_ifd;
            let color_map_offset = desc_offset + desc_len;
            let color_map_len = spec
                .color_map
                .as_ref()
                .map(|v| v.len() as u32 * 2)
                .unwrap_or(0);
            let pixel_offset = color_map_offset + color_map_len;
            let next_ifd = if i + 1 == specs.len() {
                0
            } else {
                pixel_offset + spec.pixels.len() as u32
            };

            push_u16_le(&mut data, entry_count);
            if let Some(v) = spec.new_subfile_type {
                push_ifd_long(&mut data, tag::NEW_SUBFILE_TYPE, v);
            }
            push_ifd_long(&mut data, tag::IMAGE_WIDTH, spec.width);
            push_ifd_long(&mut data, tag::IMAGE_LENGTH, spec.height);
            push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, spec.bits_per_sample);
            push_ifd_short(&mut data, tag::COMPRESSION, 1);
            push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, spec.photometric);
            push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
            push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, spec.samples_per_pixel);
            push_ifd_long(&mut data, tag::ROWS_PER_STRIP, spec.height);
            push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, spec.pixels.len() as u32);
            push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
            if let Some(desc) = spec.description {
                push_ifd_ascii(
                    &mut data,
                    tag::IMAGE_DESCRIPTION,
                    desc.len() as u32 + 1,
                    desc_offset,
                );
            }
            if let Some(color_map) = &spec.color_map {
                push_ifd_short_array(
                    &mut data,
                    tag::COLOR_MAP,
                    color_map.len() as u32,
                    color_map_offset,
                );
            }
            push_u32_le(&mut data, next_ifd);
            if let Some(desc) = spec.description {
                data.extend_from_slice(desc.as_bytes());
                data.push(0);
            }
            if let Some(color_map) = &spec.color_map {
                for &value in color_map {
                    push_u16_le(&mut data, value);
                }
            }
            data.extend_from_slice(&spec.pixels);
        }

        data
    }

    /// 1x1 gray8 TIFF carrying the given ASCII tags.
    fn tiny_tiff_with_ascii_tags(tags: &[(u16, &str)]) -> Vec<u8> {
        let entries = 9 + tags.len() as u32;
        let mut values = Vec::new();
        let values_offset = 8 + 2 + entries * 12 + 4;
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, entries as u16);
        let pixel_offset =
            values_offset + tags.iter().map(|(_, v)| v.len() as u32 + 1).sum::<u32>();
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 1);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 1);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 1);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, 1);
        for (t, value) in tags {
            let offset = values_offset + values.len() as u32;
            push_ifd_ascii(&mut data, *t, value.len() as u32 + 1, offset);
            values.extend_from_slice(value.as_bytes());
            values.push(0);
        }
        push_u32_le(&mut data, 0);
        data.extend_from_slice(&values);
        data.push(9);
        data
    }

    /// MinimalTiffReader.initFile: when any main IFD differs from the first
    /// in width, length or pixel type, every IFD is its own series (not
    /// runs of equal neighbours). MetadataTools.populatePixels then writes
    /// one Image per series named "file #n"; BaseTiffReader.initMetadataStore
    /// describes image 0 only. Java 9.0.0 on libtiff dscf0013.tif: Image:0
    /// "dscf0013.tif #1" with date and physical sizes, Image:1 "#2" bare.
    #[test]
    fn plain_tiff_multi_series_ome_has_one_named_image_per_series() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.tif");
        let page = |width: u32, description| TinyIfdSpec {
            width,
            height: 2,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description,
            color_map: None,
            pixels: vec![1; width as usize * 2],
        };
        fs::write(
            &path,
            synthetic_tiff_chain(&[
                page(4, Some("first")),
                page(4, Some("second")),
                page(2, Some("third")),
            ]),
        )
        .unwrap();
        let mut reader = TiffReader::new();
        reader.set_thumbnail_ifds_hidden(true);
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 3);
        // Image 0 is described from the first IFD whatever the series.
        reader.set_series(2).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let names: Vec<_> = ome.images.iter().map(|i| i.name.as_deref()).collect();
        assert_eq!(
            names,
            [
                Some("multi.tif #1"),
                Some("multi.tif #2"),
                Some("multi.tif #3")
            ]
        );
        let sizes: Vec<_> = ome
            .images
            .iter()
            .map(|i| i.pixels.as_ref().map(|p| (p.size_x, p.size_t)))
            .collect();
        assert_eq!(sizes, [Some((4, 1)), Some((4, 1)), Some((2, 1))]);
        assert_eq!(ome.images[0].description.as_deref(), Some("first"));
        assert!(ome.images[1..].iter().all(|i| i.description.is_none()
            && i.acquisition_date.is_none()
            && i.physical_size_x.is_none()
            && i.channels.len() == 1
            && i.planes.is_empty()));
    }

    /// Java IFD.getPixelType rounds 1-bit samples up to UINT8, so an 8-bit
    /// and a 1-bit page of the same size stay one series (libtiff text.tif:
    /// Java "Series count = 1", SizeT=2).
    #[test]
    fn plain_tiff_bilevel_page_joins_uint8_series_like_java() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.tif");
        let page = |bits_per_sample, pixels| TinyIfdSpec {
            width: 8,
            height: 1,
            bits_per_sample,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels,
        };
        fs::write(
            &path,
            synthetic_tiff_chain(&[page(8, vec![3; 8]), page(1, vec![0b1010_0000])]),
        )
        .unwrap();
        let mut reader = TiffReader::new();
        reader.set_thumbnail_ifds_hidden(true);
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.metadata().size_t, 2);
        assert_eq!(
            reader.metadata().pixel_type,
            crate::common::pixel_type::PixelType::Uint8
        );
        assert_eq!(reader.open_bytes(1).unwrap().len(), 8);
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 1);
        assert_eq!(ome.images[0].name.as_deref(), Some("mixed.tif"));
    }

    /// BaseTiffReader.initMetadataStore: DateTime -> Image AcquisitionDate via
    /// DateTools.formatDate(DATE_FORMATS, "."), Artist/HostComputer ->
    /// Experimenter; TiffReader.parseCommentGeneric -> Description. Expected
    /// values come from the Java oracle (bioformats_package.jar, TiffReader).
    #[test]
    fn base_tiff_date_time_becomes_ome_acquisition_date() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dated.tif");
        fs::write(
            &path,
            tiny_tiff_with_ascii_tags(&[
                (tag::IMAGE_DESCRIPTION, "hello world\nkey=value"),
                (tag::DATE_TIME, "2019:03:04 05:06:07"),
                (315, "Jane Q Doe"),
                (316, "host.example"),
            ]),
        )
        .unwrap();

        let mut reader = TiffReader::new();
        reader.set_thumbnail_ifds_hidden(true);
        reader.set_id(&path).unwrap();
        let ome = reader.ome_metadata().unwrap();
        let image = &ome.images[0];
        assert_eq!(
            image.acquisition_date.as_deref(),
            Some("2019-03-04T05:06:07")
        );
        // Java: "hello world; " (setImageDescription stores it verbatim).
        assert_eq!(image.description.as_deref(), Some("hello world; "));
        let experimenter = &ome.experimenters[0];
        assert_eq!(experimenter.first_name.as_deref(), Some("Jane"));
        assert_eq!(experimenter.last_name.as_deref(), Some("Q Doe"));
        assert_eq!(experimenter.email.as_deref(), Some("host.example"));
        assert_eq!(experimenter.id.as_deref(), Some("Experimenter:0"));
        assert!(matches!(
            reader.metadata().series_metadata.get("key"),
            Some(crate::common::metadata::MetadataValue::String(v)) if v == "value"
        ));
    }

    #[test]
    fn tiff_reader_comment_description_matches_java() {
        let dir = tempfile::tempdir().unwrap();
        for (name, comment, expected) in [
            ("single.tif", "just one line", Some("just one line")),
            // Java: "line one; line two; " (stored verbatim).
            (
                "ini.tif",
                "[Section]\na=1\nline one\nline two\n",
                Some("line one; line two; "),
            ),
        ] {
            let path = dir.path().join(name);
            fs::write(
                &path,
                tiny_tiff_with_ascii_tags(&[(tag::IMAGE_DESCRIPTION, comment)]),
            )
            .unwrap();
            let mut reader = TiffReader::new();
            reader.set_thumbnail_ifds_hidden(true);
            reader.set_id(&path).unwrap();
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images[0].description.as_deref(), expected, "{name}");
        }
    }

    #[test]
    fn date_tools_format_date_matches_java_oracle() {
        for (input, expected) in [
            ("2017:11:20 15:32:25", Some("2017-11-20T15:32:25")),
            ("2017:11:20 15:32:25.123", Some("2017-11-20T15:32:25.123")),
            ("20/11/2017 15:32:25", Some("2017-11-20T15:32:25")),
            ("11/20/2017 03:32:25 PM", Some("2017-11-20T15:32:25")),
            ("11/20/2017 03:32:25 am", Some("2017-11-20T03:32:25")),
            ("11/20/2017 12:00:00 AM", Some("2017-11-20T00:00:00")),
            ("11/20/2017 13:32:25 PM", None),
            ("20171120 15:32:25", Some("2017-11-20T15:32:25")),
            ("2017112 15:32:25", Some("2017-11-02T15:32:25")),
            ("2017/11/20 15:32:25", Some("2017-11-20T15:32:25")),
            ("2017-11-20T15:32:25+0200", Some("2017-11-20T13:32:25")),
            ("2017-11-20T15:32:25+02:00", Some("2017-11-20T13:32:25")),
            ("2017-11-20T15:32:25-0130", Some("2017-11-20T17:02:25")),
            ("2017-11-20T15:32:25Z", Some("2017-11-20T15:32:25")),
            ("2017-11-20T15:32:25", None),
            (" 2017:11:20 15:32:25 ", Some("2017-11-20T15:32:25")),
            ("2017:11:20 15:32:25\n", Some("2017-11-20T15:32:25")),
            ("2017:13:40 15:32:25", None),
            ("2017:02:30 15:32:25", None),
            ("2017:11:20 24:00:00", None),
            ("2017:11:20 15:32:60", None),
            ("2017:011:20 15:32:25", None),
            ("2017:11:20  15:32:25", None),
            ("garbage", None),
            ("2017:11:20 15:32", None),
            ("2017:1:2 5:3:2", Some("2017-01-02T05:03:02")),
            ("2017:11:20 15:32:25 extra", None),
            ("0000:00:00 00:00:00", None),
            ("2017:11:20 15:32:25.5", Some("2017-11-20T15:32:25.005")),
            ("2017:11:20 15:32:25.1234", Some("2017-11-20T15:32:26.234")),
            ("2017:11:20 15:32:25.abc", Some("2017-11-20T15:32:25")),
            ("2017:11:20 15:32:25.", Some("2017-11-20T15:32:25")),
            ("2017:11:20 15:32:25.12.34", None),
            ("1.2017:11:20 15:32:25", Some("0001-11-20T15:32:27.017")),
            ("12017:11:20 15:32:25", Some("12017-11-20T15:32:25")),
            ("-2017:11:20 15:32:25", Some("-2017-11-20T15:32:25")),
            ("+2017:11:20 15:32:25", Some("2017-11-20T15:32:25")),
            ("20/11/2017 15:32:25.7", Some("2017-11-20T15:32:25.007")),
        ] {
            assert_eq!(
                crate::common::date_tools::format_date_formats(input, &DATE_FORMATS, Some("."))
                    .as_deref(),
                expected,
                "{input:?}"
            );
        }
    }

    /// Java reads embedded TIFF streams through a RandomAccessInputStream over
    /// a byte array; `set_id_from_bytes` must decode the same pixels and
    /// metadata as opening the same bytes from disk, without touching `id`.
    #[test]
    fn set_id_from_bytes_matches_file_backed_reader() {
        let page = |seed: u8| TinyIfdSpec {
            width: 3,
            height: 2,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some("in-memory"),
            color_map: None,
            pixels: (0..6).map(|v| v + seed).collect(),
        };
        let bytes = synthetic_tiff_chain(&[page(0), page(10)]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.tif");
        fs::write(&path, &bytes).unwrap();
        let mut disk = TiffReader::new();
        disk.set_id(&path).unwrap();

        let mut memory = TiffReader::new();
        memory
            .set_id_from_bytes(&dir.path().join("never-created.tif"), bytes)
            .unwrap();
        assert_eq!(memory.metadata().image_count, 2);
        assert_eq!(memory.metadata().size_x, disk.metadata().size_x);
        for plane in 0..2 {
            assert_eq!(
                memory.open_bytes(plane).unwrap(),
                disk.open_bytes(plane).unwrap()
            );
        }
        assert_eq!(
            memory.open_bytes_region(1, 1, 1, 2, 1).unwrap(),
            vec![14, 15]
        );
        // A later plain set_id must not reuse the mapped bytes.
        assert!(memory
            .set_id(&dir.path().join("never-created.tif"))
            .is_err());
    }

    #[test]
    fn active_layout_reuses_offsets_until_directory_mutation_or_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("strips.tif");
        let page = TinyIfdSpec {
            width: 2,
            height: 4,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels: (0..8).collect(),
        };
        fs::write(&path, synthetic_tiff_chain(&[page])).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let ifd = reader.ifd_mut(0).unwrap();
        let start = ifd.get_u32(tag::STRIP_OFFSETS).unwrap();
        let mut offsets = vec![start, start + 2, start + 4, start + 6];
        ifd.entries
            .insert(tag::STRIP_OFFSETS, IfdValue::Long(offsets.clone()));
        ifd.entries
            .insert(tag::STRIP_BYTE_COUNTS, IfdValue::Long(vec![2; 4]));
        ifd.entries
            .insert(tag::ROWS_PER_STRIP, IfdValue::Long(vec![1]));
        let layout = reader.physical_layout(0).unwrap();
        assert_eq!(layout.contiguous_strip_end, Some(u64::from(start) + 8));
        assert_eq!(reader.open_bytes_region(0, 1, 1, 1, 2).unwrap(), [3, 5]);
        reader.compressed_level_info(0, 0).unwrap();
        assert!(Arc::ptr_eq(&layout, &reader.physical_layout(0).unwrap()));

        offsets.reverse();
        reader
            .ifd_mut(0)
            .unwrap()
            .entries
            .insert(tag::STRIP_OFFSETS, IfdValue::Long(offsets));
        assert_eq!(reader.open_bytes_region(0, 1, 1, 1, 2).unwrap(), [5, 3]);
        let reordered = reader.physical_layout(0).unwrap();
        assert!(!Arc::ptr_eq(&layout, &reordered));
        assert_eq!(reordered.contiguous_strip_end, None);

        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes_region(0, 1, 1, 1, 2).unwrap(), [3, 5]);
        assert_eq!(reader.physical_layout(0).unwrap().strip_offsets.len(), 1);
    }

    #[test]
    fn sparse_direct_strip_reads_leave_no_discarded_read_ahead() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.tif");
        let page = TinyIfdSpec {
            width: 16384,
            height: 8,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels: (0..8).flat_map(|i| std::iter::repeat_n(i, 16384)).collect(),
        };
        fs::write(&path, synthetic_tiff_chain(&[page])).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let offset = reader.ifd(0).unwrap().get_u64(tag::STRIP_OFFSETS).unwrap();
        assert_eq!(
            reader.open_bytes_region(0, 1, 2, 1, 4).unwrap(),
            [2, 3, 4, 5]
        );
        let input = &mut reader.file.as_mut().unwrap().parser.reader;
        assert!(input.buffer().is_empty());
        assert_eq!(
            input.get_mut().stream_position().unwrap(),
            offset + 5 * 16384 + 2
        );
        assert_eq!(reader.open_bytes_region(0, 1, 6, 1, 2).unwrap(), [6, 7]);
        assert_eq!(reader.open_bytes_region(0, 0, 0, 2, 1).unwrap(), [0, 0]);
    }

    #[test]
    fn short_raw_strip_crops_do_not_read_the_following_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.tif");
        let page = |pixels| TinyIfdSpec {
            width: 3,
            height: 2,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels,
        };
        fs::write(
            &path,
            synthetic_tiff_chain(&[page(vec![1, 2, 3, 4, 5]), page(vec![7; 6])]),
        )
        .unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 3, 4, 5, 0]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 2, 2).unwrap(),
            [2, 3, 5, 0]
        );
        assert_eq!(reader.open_bytes_region(0, 2, 1, 1, 1).unwrap(), [0]);
        assert_eq!(reader.open_bytes(1).unwrap(), [7; 6]);

        // A short interior strip is followed immediately by the second
        // strip. The latter must still start at the next scanline.
        let ifd = reader.ifd_mut(0).unwrap();
        let start = ifd.get_u32(tag::STRIP_OFFSETS).unwrap();
        ifd.entries
            .insert(tag::STRIP_OFFSETS, IfdValue::Long(vec![start, start + 2]));
        ifd.entries
            .insert(tag::STRIP_BYTE_COUNTS, IfdValue::Long(vec![2, 3]));
        ifd.entries
            .insert(tag::ROWS_PER_STRIP, IfdValue::Long(vec![1]));
        assert_eq!(reader.open_bytes(0).unwrap(), [1, 2, 0, 3, 4, 5]);
        assert_eq!(reader.open_bytes_region(0, 1, 1, 2, 1).unwrap(), [4, 5]);
    }

    #[test]
    fn uncompressed_stripped_region_matches_minimal_tiff_reader_direct_branch() {
        let pixels = (0u8..18).collect::<Vec<_>>();
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-direct-stripped-region-{}.tif",
            std::process::id()
        ));
        let specs = [TinyIfdSpec {
            width: 3,
            height: 2,
            bits_per_sample: 8,
            samples_per_pixel: 3,
            photometric: 2,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels,
        }];
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let region = reader.open_bytes_region(0, 1, 0, 2, 2).unwrap();

        let _ = fs::remove_file(&path);

        assert_eq!(
            region,
            vec![
                3, 6, 12, 15, // red plane
                4, 7, 13, 16, // green plane
                5, 8, 14, 17, // blue plane
            ]
        );
    }

    /// Build a Canon-style EXIF maker-note blob carrying a rational
    /// `WHITE_BALANCE_RGB_COEFFS` (tag 16385) with the given r/g/b values.
    ///
    /// We first construct the *reconstructed* self-contained little-endian TIFF
    /// `buf` exactly as `parse_canon_maker_note` expects (header at offset 0,
    /// first IFD at offset 8), choosing the Canon relocation `offset == 8`. With
    /// `offset == 8`, the inverse transform is: blob = buf[8..] ++ buf[0..8],
    /// and the last 4 bytes of buf[0..8] already encode the IFD offset 8.
    fn synthetic_canon_maker_note(r: (u32, u32), g: (u32, u32), b: (u32, u32)) -> Vec<u8> {
        const WB: u16 = 16385;
        // Reconstructed TIFF buffer `buf`.
        let mut buf = Vec::new();
        buf.extend_from_slice(b"II");
        push_u16_le(&mut buf, 42);
        push_u32_le(&mut buf, 8); // first IFD at offset 8
                                  // IFD at offset 8: one entry, rational[3] stored out-of-line.
        push_u16_le(&mut buf, 1); // entry count
                                  // Entry table is 2 + 12 + 4 = 18 bytes -> rational data starts at 8+18=26.
        let rational_offset = 26u32;
        push_ifd_rational(&mut buf, WB, 3, rational_offset);
        push_u32_le(&mut buf, 0); // next IFD
                                  // Rational data (3 x (num, den)).
        for (n, d) in [r, g, b] {
            push_u32_le(&mut buf, n);
            push_u32_le(&mut buf, d);
        }

        // Inverse of Java's relocation with offset == 8: header(8) goes to the
        // blob tail, body (buf[8..]) goes to the blob head.
        let mut blob = Vec::new();
        blob.extend_from_slice(&buf[8..]);
        blob.extend_from_slice(&buf[0..8]);
        blob
    }

    #[test]
    fn parse_canon_maker_note_reads_white_balance_rational() {
        let blob = synthetic_canon_maker_note((2u32, 1), (3u32, 4), (5u32, 2));
        let note = parse_canon_maker_note(&blob, true).expect("maker-note should parse");
        let coeffs = note.get_vec_f64(16385);
        assert_eq!(coeffs.len(), 3);
        assert!((coeffs[0] - 2.0).abs() < 1e-9);
        assert!((coeffs[1] - 0.75).abs() < 1e-9);
        assert!((coeffs[2] - 2.5).abs() < 1e-9);
        assert!(note.is_rational(16385));
    }

    #[test]
    fn dng_white_balance_extracts_coeffs_from_exif_maker_note() {
        // Full synthetic DNG: main IFD -> EXIF sub-IFD (34665) -> MAKER_NOTE
        // (37500) -> Canon white-balance rational.
        let maker_note = synthetic_canon_maker_note((2u32, 1), (3u32, 4), (5u32, 2));

        let main_ifd_offset = 8u32;
        // Main IFD carries a valid (tiny) image plus the EXIF pointer so that
        // set_id succeeds; the white-balance read does not depend on pixels.
        let main_entry_count = 9u16;
        let main_ifd_bytes = 2 + main_entry_count as u32 * 12 + 4;
        let exif_ifd_offset = main_ifd_offset + main_ifd_bytes;
        let exif_entry_count = 1u16;
        let exif_ifd_bytes = 2 + exif_entry_count as u32 * 12 + 4;
        let maker_note_offset = exif_ifd_offset + exif_ifd_bytes;
        let strip_offset = maker_note_offset + maker_note.len() as u32;
        let pixels = [0u8, 1, 2, 3]; // 2x2 grayscale UINT8

        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, main_ifd_offset);

        // Main IFD: minimal image + EXIF pointer.
        push_u16_le(&mut data, main_entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 2);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 2);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, strip_offset);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 2);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
        push_ifd_long(
            &mut data,
            super::super::nikon::EXIF_IFD_TAG,
            exif_ifd_offset,
        );
        push_u32_le(&mut data, 0);

        // EXIF IFD: just the MAKER_NOTE (undefined).
        push_u16_le(&mut data, exif_entry_count);
        push_ifd_undefined(
            &mut data,
            super::super::nikon::EXIF_MAKER_NOTE_TAG,
            &maker_note,
            maker_note_offset,
        );
        push_u32_le(&mut data, 0);

        data.extend_from_slice(&maker_note);
        data.extend_from_slice(&pixels);

        let path =
            std::env::temp_dir().join(format!("bioformats-rs-dng-wb-{}.tif", std::process::id()));
        fs::write(&path, &data).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let wb = reader.dng_white_balance();
        let _ = fs::remove_file(&path);

        let wb = wb.expect("white balance should be present");
        assert!((wb[0] - 2.0).abs() < 1e-9);
        assert!((wb[1] - 0.75).abs() < 1e-9);
        assert!((wb[2] - 2.5).abs() < 1e-9);
    }

    #[test]
    fn dng_white_balance_absent_returns_none() {
        // A plain TIFF with no EXIF pointer yields no white balance (no-op path).
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, 4);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 2);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 2);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_u32_le(&mut data, 0);

        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-dng-no-wb-{}.tif",
            std::process::id()
        ));
        fs::write(&path, &data).unwrap();
        let mut reader = TiffReader::new();
        let _ = reader.set_id(&path);
        let wb = reader.dng_white_balance();
        let _ = fs::remove_file(&path);
        assert!(wb.is_none());
    }

    fn synthetic_chunky_rgb_tiff() -> Vec<u8> {
        let entry_count = 10u16;
        let data_offset = 8 + 2 + entry_count as u32 * 12 + 4;
        let pixels = [1u8, 10, 100, 2, 20, 110];
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 2);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 1);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 2);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, data_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 3);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 1);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
        push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
        push_u32_le(&mut data, 0);
        data.extend_from_slice(&pixels);
        data
    }

    fn synthetic_chunky_multisample_gray_tiff(description: Option<&str>) -> Vec<u8> {
        let entry_count = if description.is_some() { 11u16 } else { 10u16 };
        let after_ifd = 8 + 2 + entry_count as u32 * 12 + 4;
        let desc_offset = after_ifd;
        let desc_len = description.map(|s| s.len() as u32 + 1).unwrap_or(0);
        let data_offset = desc_offset + desc_len;
        let pixels = [1u8, 10, 100, 2, 20, 110];
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 2);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 1);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, data_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 3);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 1);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, pixels.len() as u32);
        push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
        if let Some(desc) = description {
            push_ifd_ascii(
                &mut data,
                tag::IMAGE_DESCRIPTION,
                desc.len() as u32 + 1,
                desc_offset,
            );
        }
        push_u32_le(&mut data, 0);
        if let Some(desc) = description {
            data.extend_from_slice(desc.as_bytes());
            data.push(0);
        }
        data.extend_from_slice(&pixels);
        data
    }

    #[test]
    fn generic_chunky_rgb_tiff_returns_planar_channel_blocks() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-chunky-rgb-planar-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_chunky_rgb_tiff()).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().is_rgb);
        assert!(!reader.metadata().is_interleaved);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 10, 20, 100, 110]);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            vec![2, 20, 110]
        );

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn generic_multisample_non_rgb_tiff_is_rgb_style_planar() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-multisample-gray-planar-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_chunky_multisample_gray_tiff(None)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.size_c, 3);
        assert!(meta.is_rgb);
        assert!(!meta.is_interleaved);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 10, 20, 100, 110]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn plain_multipage_tiff_maps_pages_to_t_axis() {
        let specs = vec![
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 1,
                new_subfile_type: None,
                description: None,
                color_map: None,
                pixels: vec![1],
            },
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 1,
                new_subfile_type: None,
                description: None,
                color_map: None,
                pixels: vec![2],
            },
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 1,
                new_subfile_type: None,
                description: None,
                color_map: None,
                pixels: vec![3],
            },
        ];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-plain-t-axis-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(meta.image_count, 3);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.size_c, 1);
        assert_eq!(meta.size_t, 3);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);
        assert_eq!(reader.open_bytes(2).unwrap(), vec![3]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn imagej_last_page_axes_leave_first_description_and_split_pages_intact() {
        use crate::common::metadata::MetadataValue;
        let last = "ImageJ=1.53c\nimages=2\nslices=2";
        let pages = ["Microscope acquisition", last].map(|s| TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(s),
            color_map: None,
            pixels: vec![42],
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.tif");
        fs::write(&path, synthetic_tiff_chain(&pages)).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().size_z, 2);
        assert!(matches!(
            reader.metadata().series_metadata.get("ImageDescription"),
            Some(MetadataValue::String(s)) if s == "Microscope acquisition"
        ));
        assert_eq!(reader.open_bytes_region(1, 0, 0, 1, 1).unwrap(), [42]);
        reader.split_ifds_into_single_ifd_series_xyczt().unwrap();
        reader.set_series(1).unwrap();
        assert!(matches!(
            reader.metadata().series_metadata.get("ImageDescription"),
            Some(MetadataValue::String(s)) if s == last
        ));
    }

    #[test]
    fn imagej_comment_reshapes_axes_when_product_matches_ifd_count() {
        let comment = "ImageJ=1.53c\nimages=6\nchannels=3\nslices=2\nframes=1";
        let specs: Vec<_> = (0..6)
            .map(|i| TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 1,
                new_subfile_type: None,
                description: if i == 0 { Some(comment) } else { None },
                color_map: None,
                pixels: vec![i as u8],
            })
            .collect();
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-imagej-reshape-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.image_count, 6);
        assert_eq!(meta.size_z, 2);
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.size_t, 1);
        assert_eq!(meta.dimension_order, DimensionOrder::XYCZT);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn reduced_new_subfile_type_ifds_are_thumbnail_series() {
        let specs = vec![
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 1,
                new_subfile_type: None,
                description: None,
                color_map: None,
                pixels: vec![7],
            },
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 1,
                new_subfile_type: Some(1),
                description: None,
                color_map: None,
                pixels: vec![9],
            },
        ];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-reduced-thumbnail-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert!(!reader.metadata().thumbnail);
        reader.set_series(1).unwrap();
        assert!(reader.metadata().thumbnail);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![9]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn generic_tiff_hides_reduced_ifds_like_java_thumbnail_ifds() {
        // Generic pyramid TIFFs (OpenSlide CMU-1.tiff, Philips-1.tiff) mark
        // every reduced level NewSubfileType=1; Java TiffReader reports 1 series.
        let spec = |w: u32, subfile: Option<u32>, v: u8| TinyIfdSpec {
            width: w,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: subfile,
            description: None,
            color_map: None,
            pixels: vec![v; w as usize],
        };
        let specs = vec![spec(4, None, 7), spec(2, Some(1), 9), spec(1, Some(1), 11)];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-generic-reduced-hidden-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_thumbnail_ifds_hidden(true);
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7; 4]);

        let public = crate::ImageReader::open(&path).unwrap();
        assert_eq!(public.series_count(), 1);

        // Every directory flagged reduced: Java throws on its empty IFD list;
        // keep them visible rather than failing to open the file.
        let specs = vec![spec(4, Some(1), 7), spec(2, Some(1), 9)];
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();
        let mut reader = TiffReader::new();
        reader.set_thumbnail_ifds_hidden(true);
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 2);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![7; 4]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ome_multisample_non_rgb_tiff_is_rgb_style_planar_metadata() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="3" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="3"/><TiffData IFD="0" PlaneCount="1"/></Pixels></Image></OME>"#;
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-multisample-gray-planar-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_chunky_multisample_gray_tiff(Some(xml))).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.size_c, 3);
        assert_eq!(meta.image_count, 1);
        assert!(meta.is_rgb);
        assert!(!meta.is_interleaved);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![1, 2, 10, 20, 100, 110]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ome_tiff_does_not_multiply_size_c_when_samples_are_multiple_of_channels() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="2" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="4"/><TiffData IFD="0" FirstC="0" PlaneCount="1"/><TiffData IFD="1" FirstC="1" PlaneCount="1"/></Pixels></Image></OME>"#;
        let specs = vec![
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 4,
                photometric: 1,
                new_subfile_type: None,
                description: Some(xml),
                color_map: None,
                pixels: vec![1, 2, 3, 4],
            },
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 4,
                photometric: 1,
                new_subfile_type: None,
                description: None,
                color_map: None,
                pixels: vec![5, 6, 7, 8],
            },
        ];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-sizec-no-overexpand-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.size_c, 2);
        assert_eq!(meta.image_count, 2);
        assert!(meta.is_rgb);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ome_core_modulo_and_flattened_pyramid_annotations() {
        use crate::common::ome_metadata::OmeAnnotation;
        let xml = r#"<OME>
          <Image ID="Image:0">
            <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="3" SizeT="1">
              <Channel ID="Channel:0:0" SamplesPerPixel="3"><AnnotationRef ID="Modulo:1"/></Channel>
              <TiffData IFD="0" PlaneCount="1"/>
            </Pixels>
            <AnnotationRef ID="Modulo:empty"/>
            <AnnotationRef ID="Modulo:0"/>
          </Image>
          <StructuredAnnotations>
            <MapAnnotation ID="Map:0" Namespace="openmicroscopy.org/PyramidResolution"><Value><M K="1">1 1</M></Value></MapAnnotation>
            <MapAnnotation ID="Map:1" Namespace="other"><Value><M K="a">b</M></Value></MapAnnotation>
            <XMLAnnotation ID="Modulo:empty"/>
            <XMLAnnotation ID="Modulo:0"><Value><Modulo><ModuloAlongZ Type="angle"><Label>angle0</Label></ModuloAlongZ></Modulo></Value></XMLAnnotation>
            <XMLAnnotation ID="Modulo:1"><Value><Modulo><ModuloAlongT Type="phase"/></Modulo></Value></XMLAnnotation>
          </StructuredAnnotations>
        </OME>"#;
        let path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            path.path(),
            synthetic_chunky_multisample_gray_tiff(Some(xml)),
        )
        .unwrap();
        for flat in [false, true] {
            let mut reader = TiffReader::new();
            reader.set_flattened_resolutions(flat).unwrap();
            reader.set_id(path.path()).unwrap();
            assert_eq!(
                reader.metadata().modulo_z.as_ref().unwrap().labels,
                ["angle0"]
            );
            assert!(reader.metadata().modulo_t.is_none());
            let ome = reader.ome_metadata().unwrap();
            assert!(ome.images[0].modulo_t.is_none());
            assert_eq!(ome.images[0].modulo_z.as_ref().unwrap().labels, ["angle0"]);
            assert!(
                matches!(&ome.annotations[0], OmeAnnotation::MapAnnotation { id: Some(id), values, .. }
                if id == "Map:0" && values.is_empty() == flat)
            );
            assert!(
                matches!(&ome.annotations[1], OmeAnnotation::MapAnnotation { values, .. }
                if values.len() == 1 && values[0].1 == "b")
            );
        }
    }

    #[test]
    fn ome_tiff_reconciles_size_c_with_ifd_samples_per_pixel() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="1" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="1"/><TiffData IFD="0" PlaneCount="1"/></Pixels></Image></OME>"#;
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-reconcile-sizec-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_chunky_multisample_gray_tiff(Some(xml))).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.image_count, 1);
        assert_eq!(meta.size_c, 3);
        assert!(meta.is_rgb);

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images[0].pixels.as_ref().unwrap().size_c, 3);
        assert_eq!(ome.images[0].channels[0].samples_per_pixel, 3);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ome_tiff_pixel_type_falls_back_to_ifd_on_xml_mismatch() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="1" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="1"/><TiffData IFD="0" PlaneCount="1"/></Pixels></Image></OME>"#;
        let specs = vec![TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 16,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![0x34, 0x12],
        }];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-pixel-type-ifd-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!(meta.pixel_type, PixelType::Uint16);
        assert_eq!(meta.bits_per_pixel, 16);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![0x34, 0x12]);

        let ome = reader.ome_metadata().unwrap();
        let pixels = ome.images[0].pixels.as_ref().unwrap();
        assert_eq!(pixels.pixel_type, PixelType::Uint16);
        assert_eq!(pixels.bits_per_pixel, 16);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn ome_tiff_single_physical_plane_collapses_unmapped_declared_axes_like_java() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="5" SizeC="4" SizeT="3"><Channel ID="Channel:0:0" SamplesPerPixel="1"/><TiffData IFD="0" PlaneCount="1"/></Pixels></Image></OME>"#;
        let specs = vec![TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![42],
        }];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-single-plane-collapse-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert!(std::ptr::eq(reader.series_list(), reader.series.as_slice()));
        let meta = reader.metadata();
        assert_eq!(meta.image_count, 1);
        assert_eq!(meta.size_z, 1);
        assert_eq!(meta.size_c, 1);
        assert_eq!(meta.size_t, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), vec![42]);

        let ome = reader.ome_metadata().unwrap();
        let pixels = ome.images[0].pixels.as_ref().unwrap();
        assert_eq!((pixels.size_z, pixels.size_c, pixels.size_t), (1, 1, 1));
        assert_eq!(ome.images[0].channels.len(), 1);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn oversized_ome_axes_fall_back_only_for_a_local_ifd_chain() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="65536" SizeC="1" SizeT="65536"><TiffData IFD="0"/></Pixels></Image></OME>"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.ome.tif");
        let page = TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![42],
        };
        fs::write(&path, synthetic_tiff_chain(&[page])).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 1);
        assert_eq!(reader.open_bytes(0).unwrap(), [42]);

        let aliases = xml.replace("65536", "1").replace("SizeZ=\"1\"", "SizeZ=\"2\"")
            .replace(r#"<TiffData IFD="0"/>"#, r#"<TiffData IFD="0" PlaneCount="1"/><TiffData FirstZ="1" IFD="0" PlaneCount="1"/>"#);
        let file = reader.file.as_ref().unwrap();
        let series = TiffReader::build_ome_series(&file.ifds, &aliases, true, None, Some(&path))
            .unwrap()
            .unwrap();
        assert_eq!(series[0].plane_ifd_indices, [Some(0), Some(0)]);

        // A companion dataset cannot collapse to the physical local chain.
        let image = &parse_ome_tiff_images(xml)[0];
        assert!(build_ome_plane_maps(image, 0, &[Some(&path)]).is_err());
    }

    #[test]
    fn ome_tiff_zero_plane_count_does_not_fallback_to_sequential_ifds() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="1" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="1"/><TiffData IFD="0" PlaneCount="0"/></Pixels></Image></OME>"#;
        let specs = vec![TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![42],
        }];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-zero-planecount-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 0);

        assert!(reader.ome_metadata().unwrap().images.is_empty());

        reader.close().unwrap();
        let xml = xml.replace("</OME>", r#"
          <Image ID="Image:1" Name="retained"><Pixels ID="Pixels:1" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="1" SizeT="1">
            <Channel ID="Channel:1:0" SamplesPerPixel="1"/><TiffData IFD="0" PlaneCount="1"/>
          </Pixels></Image>
          <Plate ID="Plate:0" Rows="1" Columns="1"><Well ID="Well:0" Row="0" Column="0">
            <WellSample ID="WellSample:0" Index="0"><ImageRef ID="Image:1"/></WellSample>
          </Well></Plate></OME>"#);
        let mut specs = specs;
        specs[0].description = Some(&xml);
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();
        for flat in [false, true] {
            reader.set_flattened_resolutions(flat).unwrap();
            reader.set_id(&path).unwrap();
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images.len(), 1);
            assert_eq!(ome.images[0].name.as_deref(), Some("retained"));
            assert_eq!(ome.plates[0].wells[0].well_samples[0].image_ref, Some(0));
            assert_eq!(reader.open_bytes(0).unwrap(), [42]);
            reader.close().unwrap();
        }

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn unbound_foreign_uuid_cannot_use_local_pixels() {
        let xml = r#"<OME><Image><Pixels DimensionOrder="XYZCT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="1" SizeT="1"><TiffData IFD="0"><UUID>urn:uuid:b</UUID></TiffData></Pixels></Image></OME>"#;
        let images = parse_ome_tiff_images(xml);
        assert_eq!(images[0].tiff_data[0].uuid.as_deref(), Some("urn:uuid:b"));
        let path = Some(Path::new("local.tif"));
        assert!(CompanionPaths::new(&images, None, path, Some("urn:uuid:a")).is_err());
        assert!(CompanionPaths::new(&images, None, path, Some("urn:uuid:b")).is_ok());
        assert!(CompanionPaths::new(&images, None, path, None).is_ok());
        assert!(CompanionPaths::new(&images, None, None, None).is_err());
    }

    #[test]
    fn ome_tiff_missing_companion_file_errors_like_java() {
        let xml = r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="2" SizeT="1"><Channel ID="Channel:0:0" SamplesPerPixel="1"/><Channel ID="Channel:0:1" SamplesPerPixel="1"/><TiffData IFD="0" FirstC="0" PlaneCount="1"><UUID FileName="missing-companion.ome.tif">urn:uuid:missing-test</UUID></TiffData></Pixels></Image></OME>"#;
        let specs = vec![TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![42],
        }];
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ome-missing-companion-{}.ome.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_tiff_chain(&specs)).unwrap();

        let mut reader = TiffReader::new();
        let err = reader.set_id(&path).unwrap_err().to_string();

        let _ = fs::remove_file(&path);

        assert!(err.contains("Missing file missing-companion.ome.tif"));
        assert!(err.contains("urn:uuid:missing-test"));
    }

    // Small single-strip files. The optional second IFD is either an ordinary
    // page of a different sample format, or a child at half width.
    fn sample_file(
        le: bool,
        bits: u16,
        format: u16,
        value: u64,
        second: Option<u16>,
        pyramid: bool,
    ) -> Vec<u8> {
        let short = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let long = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut bytes = if le { b"II".to_vec() } else { b"MM".to_vec() };
        bytes.extend(short(42));
        bytes.extend(long(8));
        for (page, fmt) in std::iter::once(format).chain(second).enumerate() {
            let child = page == 0 && pyramid;
            let n = 10 + u16::from(child);
            let start = bytes.len() as u32 + 6 + 12 * u32::from(n);
            let width = if page != 0 && pyramid { 1 } else { 2 };
            let length = width * u32::from(bits / 8);
            let next = start + length;
            bytes.extend(short(n));
            for (key, v) in [
                (256, width),
                (257, 1),
                (258, bits.into()),
                (259, 1),
                (262, 1),
                (273, start),
                (277, 1),
                (278, 1),
                (279, length),
                (330, next),
                (339, fmt.into()),
            ] {
                if key == 330 && !child {
                    continue;
                }
                let is_long = matches!(key, 256 | 257 | 273 | 278 | 279 | 330);
                bytes.extend(short(key));
                bytes.extend(short(if is_long { 4 } else { 3 }));
                bytes.extend(long(1));
                if is_long {
                    bytes.extend(long(v));
                } else {
                    bytes.extend(short(v as u16));
                    bytes.extend([0, 0]);
                }
            }
            bytes.extend(long(if second.is_some() && page == 0 && !child {
                next
            } else {
                0
            }));
            if width == 2 {
                bytes.resize(bytes.len() + usize::from(bits / 8), 0);
            }
            let size = usize::from(bits / 8);
            if le {
                bytes.extend(&value.to_le_bytes()[..size]);
            } else {
                bytes.extend(&value.to_be_bytes()[8 - size..]);
            }
        }
        bytes
    }

    #[test]
    fn signed_packed_samples_extend_after_photometric_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signed-packed.tif");
        for le in [false, true] {
            for bits in [3u16, 7, 9, 12, 15, 17, 20, 23, 25, 31] {
                // A zero followed by -1, with each row padded to a byte.
                let mut file = sample_file(le, bits, 2, 0, None, false);
                file.truncate(file.len() - 2 * usize::from(bits / 8));
                let row_len = usize::from((2 * bits).div_ceil(8));
                let count = row_len as u32;
                // StripByteCounts in the ninth directory entry.
                let pos = 10 + 8 * 12 + 8;
                file[pos..pos + 4].copy_from_slice(&if le {
                    count.to_le_bytes()
                } else {
                    count.to_be_bytes()
                });
                let packed = ((1u64 << bits) - 1) << (row_len * 8 - 2 * bits as usize);
                file.extend(&packed.to_be_bytes()[8 - row_len..]);
                fs::write(&path, file).unwrap();
                let mut reader = TiffReader::new();
                reader.set_id(&path).unwrap();
                let bytes = reader.metadata().pixel_type.bytes_per_sample();
                let zeros = vec![0; bytes];
                let negative = vec![255; bytes];
                assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), negative);
                assert_eq!(
                    reader.open_bytes(0).unwrap(),
                    [&zeros[..], &negative[..]].concat()
                );
                reader
                    .ifd_mut(0)
                    .unwrap()
                    .entries
                    .insert(tag::PHOTOMETRIC_INTERPRETATION, IfdValue::Short(vec![0]));
                assert_eq!(
                    reader.open_bytes(0).unwrap(),
                    [&negative[..], &zeros[..]].concat()
                );
            }
        }
    }

    #[test]
    fn packed_tile_crops_cross_columns_and_rows_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("packed-tiles.tif");
        for planar in [false, true] {
            // Four 2x2 tiles, two samples per pixel. The second sample
            // counts down while the first counts up across the raster.
            let mut pixels = Vec::new();
            for channel in 0..if planar { 2 } else { 1 } {
                for base in [0u8, 2, 8, 10] {
                    for row in [base, base + 4] {
                        if planar {
                            let pair = row * 16 + row + 1;
                            pixels.push(if channel == 0 { pair } else { !pair });
                        } else {
                            for n in [row, row + 1] {
                                pixels.push(n * 16 + (15 - n));
                            }
                        }
                    }
                }
            }
            let page = TinyIfdSpec {
                width: 4,
                height: 4,
                bits_per_sample: 4,
                samples_per_pixel: 2,
                photometric: 1,
                new_subfile_type: None,
                description: None,
                color_map: None,
                pixels,
            };
            fs::write(&path, synthetic_tiff_chain(&[page])).unwrap();
            let mut reader = TiffReader::new();
            reader.set_id(&path).unwrap();
            let ifd = reader.ifd_mut(0).unwrap();
            let start = ifd.get_u32(tag::STRIP_OFFSETS).unwrap();
            let len = if planar { 2 } else { 4 };
            let n = 16 / len;
            ifd.entries.insert(
                tag::PLANAR_CONFIGURATION,
                IfdValue::Short(vec![if planar { 2 } else { 1 }]),
            );
            ifd.entries.insert(tag::TILE_WIDTH, IfdValue::Long(vec![2]));
            ifd.entries
                .insert(tag::TILE_LENGTH, IfdValue::Long(vec![2]));
            ifd.entries.insert(
                tag::TILE_OFFSETS,
                IfdValue::Long((0..n).map(|i| start + i * len).collect()),
            );
            ifd.entries
                .insert(tag::TILE_BYTE_COUNTS, IfdValue::Long(vec![len; n as usize]));
            assert_eq!(
                reader.open_bytes_region(0, 1, 1, 2, 2).unwrap(),
                [5, 6, 9, 10, 10, 9, 6, 5]
            );
        }
    }

    #[test]
    fn widen_tiff_samples_after_full_and_regional_reads() {
        let path = std::env::temp_dir().join(format!("bf-widen-{}.tif", std::process::id()));
        for le in [false, true] {
            for (bits, fmt, value, expected) in [
                (16, 3, 0x3c00, 1f32.to_bits()),
                (16, 3, 1, 2f32.powi(-24).to_bits()),
                (16, 3, 0xfc00, f32::NEG_INFINITY.to_bits()),
                (24, 3, 0x3f0000, 1f32.to_bits()),
                (24, 1, 0x80abcd, 0x80abcd),
                (24, 2, 0xfffffe, 0xfffffffe),
            ] {
                fs::write(&path, sample_file(le, bits, fmt, value, None, false)).unwrap();
                let mut reader = TiffReader::new();
                reader.set_id(&path).unwrap();
                let word = if le {
                    expected.to_le_bytes()
                } else {
                    expected.to_be_bytes()
                };
                assert_eq!(reader.metadata().pixel_type.bytes_per_sample(), 4);
                assert_eq!(reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(), word);
                assert_eq!(reader.open_bytes(0).unwrap(), [[0; 4], word].concat());
            }
            fs::write(&path, sample_file(le, 64, 1, 1, None, false)).unwrap();
            assert!(TiffReader::new().set_id(&path).is_err());
            fs::write(&path, sample_file(le, 32, 1, 1, Some(3), false)).unwrap();
            let mut reader = TiffReader::new();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.series_count(), 2);
            reader.set_series(1).unwrap();
            assert_eq!(reader.metadata().pixel_type, crate::PixelType::Float32);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn companion_ignores_omitted_images_and_literal_file_references() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.companion.ome");
        fs::write(
            dir.path().join("pixels.tif"),
            sample_file(true, 16, 1, 0x1234, None, false),
        )
        .unwrap();
        fs::write(&path, r#"<OME>
          <Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint16" SizeX="2" SizeY="1" SizeZ="1" SizeC="1" SizeT="1">
            <TiffData PlaneCount="0"><UUID FileName="deleted.tif">urn:uuid:a</UUID></TiffData>
          </Pixels></Image>
          <Image ID="Image:1"><Pixels ID="Pixels:1" DimensionOrder="XYCZT" Type="uint16" SizeX="2" SizeY="1" SizeZ="1" SizeC="2" SizeT="1">
            <!-- <TiffData><UUID FileName="unused.tif">urn:uuid:b</UUID></TiffData> -->
            <TiffData FirstC="0" PlaneCount="1"><UUID>urn:<!-- old --><![CDATA[uuid:]]>&#98;</UUID></TiffData>
            <TiffData FirstC="1" PlaneCount="1"><UUID FileName="pixels.tif">urn:uuid:b</UUID></TiffData>
          </Pixels></Image>
        </OME>"#).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), 1);
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 0, 0x34, 0x12]);
        assert_eq!(reader.open_bytes(1).unwrap(), [0, 0, 0x34, 0x12]);
    }

    #[test]
    fn external_pyramid_uses_per_plane_ifds_and_normalizes_endian() {
        let dir = std::env::temp_dir().join(format!("bf-mixed-pyramid-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.companion.ome");
        fs::write(
            dir.join("a&b.tif"),
            sample_file(true, 16, 1, 0x1234, Some(1), true),
        )
        .unwrap();
        fs::write(
            dir.join("b.tif"),
            sample_file(false, 16, 1, 0x5678, Some(1), true),
        )
        .unwrap();
        fs::write(&path,r#"<OME>
          <Plate ID="Plate:0" Rows="1" Columns="1"><Well ID="Well:0" Row="0" Column="0">
          <WellSample ID="WellSample:0" Index="0"><ImageRef ID="Image:1"/></WellSample>
          </Well></Plate>
          <Image ID="Image:0" Name="first"><Pixels ID="Pixels:0" PhysicalSizeX="0.5" PhysicalSizeY="2" DimensionOrder="XYCZT" Type="uint16" SizeX="2" SizeY="1" SizeZ="1" SizeC="2" SizeT="1">
          <Channel ID="Channel:0:0" SamplesPerPixel="1"/><Channel ID="Channel:0:1" SamplesPerPixel="1"/>
          <TiffData IFD="0" FirstC="0" PlaneCount="1"><UUID FileName="a&amp;b.tif">urn:uuid:a</UUID></TiffData>
          <TiffData IFD="0" FirstC="1" PlaneCount="1"><ome:UUID xmlns:ome="http://www.openmicroscopy.org/Schemas/OME/2016-06">urn:uuid:&#98;</ome:UUID></TiffData>
          </Pixels></Image><Image ID="Image:1" Name="second"><Pixels ID="Pixels:1" PhysicalSizeX="3" DimensionOrder="XYCZT" Type="uint16" SizeX="2" SizeY="1" SizeZ="1" SizeC="1" SizeT="1">
          <Channel ID="Channel:1:0" SamplesPerPixel="1"/>
          <TiffData IFD="0" FirstC="0" PlaneCount="1"><UUID FileName="b.tif">urn:uuid:b</UUID></TiffData>
          </Pixels></Image></OME>"#).unwrap();
        let mut reader = TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.resolution_count(), 2);
        assert_eq!(reader.open_bytes(1).unwrap(), [0, 0, 0x78, 0x56]);
        reader.set_resolution(1).unwrap();
        assert_eq!(reader.metadata().size_x, 1);
        let source = reader.ome_xml_str().unwrap().to_owned();
        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.images.len(), 2);
        assert_eq!(ome.images[0].pixels.as_ref().unwrap().size_x, 2);
        assert_eq!(ome.images[0].physical_size_x, Some(0.5));
        assert_eq!(ome.plates[0].wells[0].well_samples[0].image_ref, Some(1));
        assert_eq!(reader.open_bytes(0).unwrap(), [0x34, 0x12]);
        assert_eq!(
            reader.open_bytes_region(1, 0, 0, 1, 1).unwrap(),
            [0x78, 0x56]
        );
        assert_eq!(
            reader.open_compressed_bytes(1, 0, 0).unwrap().unwrap(),
            [0x56, 0x78]
        );
        reader.set_series(1).unwrap();
        assert!(!reader.metadata().is_little_endian);
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 0, 0x56, 0x78]);
        reader.close().unwrap();
        for explicit in [false, true] {
            reader.set_flattened_resolutions(!explicit).unwrap();
            reader.set_id(&path).unwrap();
            if explicit {
                reader.flatten_resolutions_into_series().unwrap();
            }
            assert_eq!(reader.series_count(), 4);
            reader.set_series(3).unwrap();
            assert_eq!(reader.ome_xml_str(), Some(source.as_str()));
            let ome = reader.ome_metadata().unwrap();
            assert_eq!(ome.images.len(), 4);
            assert_eq!(ome.plates[0].wells[0].well_samples[0].image_ref, Some(2));
            let xml = ome.to_ome_xml(reader.metadata());
            for (i, image) in ome.images.iter().enumerate() {
                let pixels = image.pixels.as_ref().unwrap();
                assert_eq!(pixels.size_x, [2, 1, 2, 1][i]);
                assert_eq!(pixels.is_little_endian, i < 2);
                assert_eq!(
                    image.name.as_deref(),
                    Some(if i < 2 { "first" } else { "second" })
                );
                assert_eq!(image.physical_size_x, Some([0.5, 1., 3., 6.][i]));
                assert_eq!(image.physical_size_y, (i < 2).then_some(2.));
                for what in ["Image", "Pixels"] {
                    assert_eq!(
                        xml.matches(&format!(r#"<{what} ID="{what}:{i}""#)).count(),
                        1
                    );
                }
                assert_eq!(
                    xml.matches(&format!(r#"<Channel ID="Channel:{i}:0""#))
                        .count(),
                    1
                );
            }
            reader.close().unwrap();
        }
        let conflict = source.replace("urn:uuid:a", "urn:uuid:b");
        fs::write(&path, conflict).unwrap();
        let err = reader.set_id(&path).unwrap_err().to_string();
        assert!(err.contains("Inconsistent filenames for UUID urn:uuid:b"));
        for name in ["a&b.tif", "b.tif", "test.companion.ome"] {
            fs::remove_file(dir.join(name)).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn inconsistent_companion_subifds_keep_only_readable_levels() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.companion.ome");
        fs::write(&path, r#"<OME><Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint16" SizeX="2" SizeY="1" SizeC="2" SizeZ="1" SizeT="1">
          <TiffData FirstC="0" IFD="0" PlaneCount="1"><UUID FileName="a.tif">urn:uuid:a</UUID></TiffData>
          <TiffData FirstC="1" IFD="0" PlaneCount="1"><UUID FileName="b.tif">urn:uuid:b</UUID></TiffData>
        </Pixels></Image></OME>"#).unwrap();
        fs::write(
            dir.path().join("a.tif"),
            sample_file(true, 16, 1, 7, Some(1), true),
        )
        .unwrap();
        for width in [None, Some(0u32), Some(2), Some(1)] {
            let mut other = sample_file(true, 16, 1, 9, Some(1), true);
            let pointer = 10 + 9 * 12 + 8;
            let child =
                u32::from_le_bytes(other[pointer..pointer + 4].try_into().unwrap()) as usize;
            if let Some(width) = width {
                other[child + 10..child + 14].copy_from_slice(&width.to_le_bytes());
                other[child + 106..child + 110].copy_from_slice(&(width * 2).to_le_bytes());
                other.resize(child + 126 + width as usize * 2, 0);
            } else {
                other[pointer..pointer + 4].fill(0);
            }
            fs::write(dir.path().join("b.tif"), other).unwrap();
            let mut reader = TiffReader::new();
            reader.set_flattened_resolutions(false).unwrap();
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(1).unwrap(), [0, 0, 9, 0]);
            assert_eq!(
                reader.resolution_count(),
                if width == Some(1) { 2 } else { 1 }
            );
            if width == Some(1) {
                reader.set_resolution(1).unwrap();
                assert_eq!(reader.open_bytes(1).unwrap(), [9, 0]);
            }
        }
    }

    #[test]
    fn alternating_companion_discovery_groups_files_but_keeps_logical_plane_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.companion.ome");
        for i in 0..3 {
            fs::write(
                dir.path().join(format!("{i}.tif")),
                sample_file(i != 1, 16, 1, 100 + i, Some(1), true),
            )
            .unwrap();
        }
        let first = [2u32, 0, 1, 2, 0, 1];
        let mut xml = String::from("<OME>");
        for (s, &start) in first.iter().enumerate() {
            xml.push_str(&format!(r#"<Image ID="Image:{s}"><Pixels ID="Pixels:{s}" DimensionOrder="XYCZT" Type="uint16" SizeX="2" SizeY="1" SizeC="3" SizeZ="1" SizeT="1">"#));
            for c in 0..3 {
                let i = (start + c) % 3;
                xml.push_str(&format!(r#"<TiffData FirstC="{c}" IFD="0" PlaneCount="1"><UUID FileName="{i}.tif">urn:uuid:{i}</UUID></TiffData>"#));
            }
            xml.push_str("</Pixels></Image>");
        }
        xml.push_str("</OME>");
        fs::write(&path, &xml).unwrap();
        let mut reader = TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.series_count(), first.len());
        // The appended directories record the actual file visit order.
        let mut visits: Vec<_> = reader.external_sub_ifds.iter().collect();
        visits.sort_unstable_by_key(|(index, _)| **index);
        // Six series share the same three physical subdirectories.
        assert_eq!(visits.len(), 3);
        assert_eq!(
            visits
                .windows(2)
                .filter(|v| v[0].1.path != v[1].1.path)
                .count(),
            2
        );
        let check = |meta: &ImageMetadata| {
            assert!(
                matches!(meta.series_metadata.get("ImageDescription"), Some(crate::common::metadata::MetadataValue::String(value)) if value == &xml)
            );
        };
        check(&reader.metadata_at(5, 1).unwrap());
        for (s, start) in first.into_iter().enumerate() {
            reader.set_series(s).unwrap();
            assert_eq!(reader.metadata().is_little_endian, start != 1);
            check(reader.metadata());
            assert_eq!(
                reader
                    .series
                    .iter()
                    .filter(|s| s.metadata.series_metadata.contains_key("ImageDescription"))
                    .count(),
                1
            );
            reader.set_resolution(1).unwrap();
            check(reader.metadata());
            for c in 0..3 {
                let i = (start + c) % 3;
                let pixels = |le| {
                    if le {
                        [100 + i as u8, 0]
                    } else {
                        [0, 100 + i as u8]
                    }
                };
                assert_eq!(reader.open_bytes(c).unwrap(), pixels(start != 1));
                assert_eq!(
                    reader.open_compressed_bytes(c, 0, 0).unwrap().unwrap(),
                    pixels(i != 1)
                );
            }
        }
        for s in reader.series_list() {
            check(&s.metadata);
        }
        reader.flatten_resolutions_into_series().unwrap();
        assert_eq!(reader.series_count(), 12);
        reader.set_series(7).unwrap();
        check(reader.metadata());
        for s in reader.series_list_mut() {
            check(&s.metadata);
        }
        reader.series_list_mut()[1]
            .metadata
            .series_metadata
            .remove("ImageDescription");
        reader.set_series(1).unwrap();
        assert!(!reader
            .metadata()
            .series_metadata
            .contains_key("ImageDescription"));
    }

    #[test]
    fn companion_reads_share_a_bounded_working_set() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..=MAX_COMPANION_READERS)
            .map(|i| {
                let path = dir.path().join(format!("{i}.tif"));
                fs::write(&path, sample_file(true, 16, 1, i as u64, None, false)).unwrap();
                path
            })
            .collect();
        let mut reader = TiffReader::new();
        reader.set_id(&paths[0]).unwrap();
        let series = &mut reader.series[0];
        series.metadata.image_count = paths.len() as u32;
        series.external_planes = paths
            .iter()
            .map(|path| {
                Some(ExternalPlane {
                    path: path.clone(),
                    ifd: 0,
                    sub_offset: None,
                })
            })
            .collect();
        for i in 0..MAX_COMPANION_READERS {
            assert_eq!(reader.open_bytes(i as u32).unwrap(), [0, 0, i as u8, 0]);
        }
        // Looking up the first palette refreshes the same cache entry.
        assert!(reader.lookup_table(0).unwrap().is_none());
        reader.open_bytes(MAX_COMPANION_READERS as u32).unwrap();
        {
            let cache = reader.companion_readers.lock().unwrap();
            assert_eq!(cache.0.len(), MAX_COMPANION_READERS);
            assert!(cache.0.iter().any(|r| r.path.as_ref() == Some(&paths[0])));
            assert!(!cache.0.iter().any(|r| r.path.as_ref() == Some(&paths[1])));
        }
        assert_eq!(reader.open_bytes(1).unwrap(), [0, 0, 1, 0]);
    }

    #[test]
    fn cached_sub_ifd_cannot_satisfy_missing_main_ifd() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyramid.tif");
        fs::write(&path, sample_file(true, 16, 1, 123, Some(1), true)).unwrap();
        let mut file = TiffFile::open_physical(&path).unwrap();
        let mut plane = ExternalPlane {
            sub_offset: Some(file.ifds[0].get_vec_u64(tag::SUB_IFD)[0]),
            path,
            ifd: 0,
        };
        assert_eq!(file.physical_index(&plane).unwrap(), 1);
        plane.ifd = 1;
        plane.sub_offset = None;
        assert!(matches!(
            file.physical_index(&plane),
            Err(BioFormatsError::PlaneOutOfRange(1))
        ));
    }

    #[test]
    fn missing_grouped_rgb_companion_returns_one_blank_sample_group() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.companion.ome");
        fs::write(
            dir.path().join("rgb.tif"),
            synthetic_chunky_multisample_gray_tiff(None),
        )
        .unwrap();
        fs::write(&path, r#"<OME><Image ID="Image:0">
          <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="6" SizeT="1">
            <Channel ID="Channel:0:0" SamplesPerPixel="3"/><Channel ID="Channel:0:1" SamplesPerPixel="3"/>
            <TiffData IFD="0" PlaneCount="2"><UUID FileName="rgb.tif">urn:uuid:rgb</UUID></TiffData>
          </Pixels></Image></OME>"#).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap().len(), 6);
        assert_eq!(reader.open_bytes(1).unwrap(), [0; 6]);
        assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(), [0; 3]);
        assert!(reader.open_bytes_region(1, 2, 0, 1, 1).is_err());
        assert_eq!(reader.open_thumb_bytes(1).unwrap(), [0; 6]);
    }

    #[test]
    fn multifile_dataset_does_not_replace_missing_local_planes_from_other_images() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.ome.tif");
        let xml = r#"<OME UUID="urn:uuid:local">
          <Image ID="Image:0"><Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="1" SizeT="1">
            <TiffData IFD="0" PlaneCount="1"><UUID FileName="other.tif">urn:uuid:other</UUID></TiffData>
          </Pixels></Image>
          <Image ID="Image:1"><Pixels ID="Pixels:1" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="2" SizeC="1" SizeT="1">
            <TiffData IFD="0" PlaneCount="2"><UUID FileName="local.ome.tif">urn:uuid:local</UUID></TiffData>
          </Pixels></Image>
          <Image ID="Image:2"><Pixels ID="Pixels:2" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="1" SizeT="1">
            <TiffData IFD="2" PlaneCount="1"><UUID>urn:uuid:local</UUID></TiffData>
          </Pixels></Image></OME>"#;
        fs::write(
            dir.path().join("other.tif"),
            sample_file(true, 8, 1, 21, None, false),
        )
        .unwrap();
        let page = TinyIfdSpec {
            width: 2,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![30, 31],
        };
        fs::write(&local, synthetic_tiff_chain(&[page])).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&local).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 21]);
        reader.set_series(1).unwrap();
        assert_eq!(reader.metadata().image_count, 2);
        assert_eq!(reader.open_bytes(0).unwrap(), [30, 31]);
        assert_eq!(reader.open_bytes(1).unwrap(), [0, 0]);
        reader.set_series(2).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 0]);
    }

    #[test]
    fn mixed_stack_missing_local_ifd_keeps_declared_plane_and_region_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.ome.tif");
        let xml = r#"<OME UUID="urn:uuid:local"><Image ID="Image:0">
          <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="2" SizeY="1" SizeZ="1" SizeC="3" SizeT="1">
            <TiffData IFD="0" FirstC="0" PlaneCount="1"><UUID FileName="other.tif">urn:uuid:other</UUID></TiffData>
            <TiffData IFD="0" FirstC="1" PlaneCount="2"><UUID>urn:uuid:local</UUID></TiffData>
          </Pixels></Image></OME>"#;
        fs::write(
            dir.path().join("other.tif"),
            sample_file(true, 8, 1, 21, None, false),
        )
        .unwrap();
        let page = TinyIfdSpec {
            width: 2,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some(xml),
            color_map: None,
            pixels: vec![30, 31],
        };
        fs::write(&local, synthetic_tiff_chain(&[page])).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&local).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [0, 21]);
        assert_eq!(reader.open_bytes(1).unwrap(), [30, 31]);
        assert_eq!(reader.open_bytes(2).unwrap(), [0, 0]);
        assert_eq!(reader.open_bytes_region(2, 1, 0, 1, 1).unwrap(), [0]);
        assert_eq!(reader.open_thumb_bytes(2).unwrap(), [0, 0]);
        assert!(reader.open_bytes_region(2, 2, 0, 1, 1).is_err());
        assert!(reader.open_bytes(3).is_err());
    }

    #[test]
    fn oversized_blank_ome_plane_keeps_small_regions_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.companion.ome");
        fs::write(
            dir.path().join("other.tif"),
            sample_file(true, 8, 1, 21, None, false),
        )
        .unwrap();
        fs::write(&path, r#"<OME><Image ID="Image:0">
          <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="65536" SizeY="65536" SizeZ="1" SizeC="1" SizeT="1">
            <Channel ID="Channel:0:0" SamplesPerPixel="1"/>
            <TiffData IFD="8" PlaneCount="1"><UUID FileName="other.tif">urn:uuid:other</UUID></TiffData>
          </Pixels></Image></OME>"#).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert!(reader.open_bytes(0).is_err());
        assert_eq!(
            reader.open_bytes_region(0, 65534, 65535, 2, 1).unwrap(),
            [0, 0]
        );
    }

    #[test]
    fn alternating_companions_reuse_ifds_and_first_plane_palette() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.ome.tif");
        let companion = dir.path().join("first.tif");
        let xml = r#"<OME UUID="urn:uuid:local"><Image ID="Image:0">
          <Pixels ID="Pixels:0" DimensionOrder="XYCZT" Type="uint8" SizeX="1" SizeY="1" SizeZ="1" SizeC="2" SizeT="2">
            <Channel ID="Channel:0:0" SamplesPerPixel="1"/><Channel ID="Channel:0:1" SamplesPerPixel="1"/>
            <TiffData IFD="0" FirstC="0" PlaneCount="1"><UUID FileName="first.tif">urn:uuid:first</UUID></TiffData>
            <TiffData IFD="0" FirstC="1" PlaneCount="1"><UUID>urn:uuid:local</UUID></TiffData>
            <TiffData IFD="1" FirstC="0" FirstT="1" PlaneCount="1"><UUID FileName="first.tif">urn:uuid:first</UUID></TiffData>
            <TiffData IFD="1" FirstC="1" FirstT="1" PlaneCount="1"><UUID>urn:uuid:local</UUID></TiffData>
          </Pixels></Image></OME>"#;
        for (path, channel, description) in [(&companion, 0, None), (&local, 1, Some(xml))] {
            let mut map = vec![0; 768];
            map[channel * 256 + 1] = 65535;
            let page = TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 3,
                new_subfile_type: None,
                description,
                color_map: Some(map),
                pixels: vec![1],
            };
            fs::write(path, synthetic_tiff_chain(&[page])).unwrap();
        }
        let mut reader = TiffReader::new();
        reader.set_id(&local).unwrap();
        assert_eq!(
            reader.metadata().lookup_table.as_ref().unwrap().red[1],
            65535
        );
        assert_eq!(reader.lookup_table(0).unwrap().unwrap().red[1], 65535);
        assert_eq!(reader.lookup_table(1).unwrap().unwrap().green[1], 65535);
        for plane in [2, 3] {
            assert!(reader.lookup_table(plane).unwrap().is_none());
            assert_eq!(
                crate::common::thumbnail::open_thumb_bytes(&mut reader, plane, None).unwrap(),
                [0]
            );
        }
        assert!(reader.lookup_table(4).is_err());
        reader.close().unwrap();

        let mut cache = CompanionFiles::default();
        cache.get(&companion).unwrap().sub_indices.insert(17, 1);
        cache.get(&local).unwrap().sub_indices.insert(17, 2);
        assert_eq!(cache.get(&companion).unwrap().sub_indices[&17], 1);
        assert_eq!(cache.get(&local).unwrap().sub_indices[&17], 2);
    }

    #[test]
    fn tiff_palette_follows_selected_page() {
        let path = std::env::temp_dir().join(format!("bf-page-colors-{}.tif", std::process::id()));
        let pages = [0, 1].map(|channel| {
            let mut map = vec![0; 768];
            map[channel * 256 + 1] = 65535;
            TinyIfdSpec {
                width: 1,
                height: 1,
                bits_per_sample: 8,
                samples_per_pixel: 1,
                photometric: 3,
                new_subfile_type: None,
                description: None,
                color_map: Some(map),
                pixels: vec![1],
            }
        });
        fs::write(&path, synthetic_tiff_chain(&pages)).unwrap();
        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.lookup_table(0).unwrap().unwrap().red[1], 65535);
        assert_eq!(reader.lookup_table(1).unwrap().unwrap().green[1], 65535);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn palette_photometric_is_indexed_only_when_color_map_exists() {
        let no_map = vec![TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 3,
            new_subfile_type: None,
            description: None,
            color_map: None,
            pixels: vec![0],
        }];
        let with_map = vec![TinyIfdSpec {
            width: 1,
            height: 1,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 3,
            new_subfile_type: None,
            description: None,
            color_map: Some(vec![0, 65535, 0, 65535, 0, 65535]),
            pixels: vec![1],
        }];
        let no_map_path = std::env::temp_dir().join(format!(
            "bioformats-rs-palette-no-map-{}.tif",
            std::process::id()
        ));
        let with_map_path = std::env::temp_dir().join(format!(
            "bioformats-rs-palette-with-map-{}.tif",
            std::process::id()
        ));
        fs::write(&no_map_path, synthetic_tiff_chain(&no_map)).unwrap();
        fs::write(&with_map_path, synthetic_tiff_chain(&with_map)).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&no_map_path).unwrap();
        assert!(!reader.metadata().is_indexed);
        assert!(reader.metadata().lookup_table.is_none());

        let mut reader = TiffReader::new();
        reader.set_id(&with_map_path).unwrap();
        assert!(reader.metadata().is_indexed);
        assert!(reader.metadata().lookup_table.is_some());

        let _ = fs::remove_file(&no_map_path);
        let _ = fs::remove_file(&with_map_path);
    }

    #[test]
    fn restart_window_cropped_band_finish_planarizes_samples() {
        let chunky = vec![1u8, 10, 100, 2, 20, 110];
        assert_eq!(
            finish_get_samples(chunky.clone(), 2, 1, 3, 1, true, "test").unwrap(),
            vec![1, 2, 10, 20, 100, 110]
        );
        assert_eq!(
            finish_get_samples(chunky.clone(), 2, 1, 3, 1, false, "test").unwrap(),
            chunky
        );
    }

    fn synthetic_ycbcr_reference_black_white_tiff() -> Vec<u8> {
        let entry_count = 12u16;
        let rbw_offset = 8 + 2 + entry_count as u32 * 12 + 4;
        let data_offset = rbw_offset + 6 * 8;
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        push_u16_le(&mut data, entry_count);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 1);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 1);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 6);
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, data_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 3);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 1);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, 3);
        push_ifd_short(&mut data, tag::PLANAR_CONFIGURATION, 1);
        push_u16_le(&mut data, tag::YCBCR_SUBSAMPLING);
        push_u16_le(&mut data, 3);
        push_u32_le(&mut data, 2);
        push_u16_le(&mut data, 1);
        push_u16_le(&mut data, 1);
        push_ifd_rational(&mut data, tag::REFERENCE_BLACK_WHITE, 6, rbw_offset);
        push_u32_le(&mut data, 0);
        for (n, d) in [(16, 1), (235, 1), (128, 1), (240, 1), (128, 1), (240, 1)] {
            push_u32_le(&mut data, n);
            push_u32_le(&mut data, d);
        }
        data.extend_from_slice(&[235, 128, 128]);
        data
    }

    #[test]
    fn non_jpeg_ycbcr_reference_black_white_subtracts_black_refs_only() {
        let path = std::env::temp_dir().join(format!(
            "bioformats-rs-ycbcr-rbw-{}.tif",
            std::process::id()
        ));
        fs::write(&path, synthetic_ycbcr_reference_black_white_tiff()).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), vec![219, 219, 219]);

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn imagej_comment_populates_standard_metadata() {
        use crate::common::metadata::MetadataValue;

        let comment = "ImageJ=1.53c\nimages=10\nslices=5\nframes=2\nunit=micron\n\
                       spacing=-0.5\nfinterval=1.25\nxorigin=12\nyorigin=34\nmode=color";
        let mut out: HashMap<String, MetadataValue> = HashMap::new();

        assert!(check_comment_imagej(comment));
        parse_comment_imagej(comment, &mut out);

        let str_val = |out: &HashMap<String, MetadataValue>, k: &str| match out.get(k) {
            Some(MetadataValue::String(s)) => s.clone(),
            other => panic!("expected String for {k}, got {other:?}"),
        };
        let float_val = |out: &HashMap<String, MetadataValue>, k: &str| match out.get(k) {
            Some(MetadataValue::Float(v)) => *v,
            other => panic!("expected Float for {k}, got {other:?}"),
        };
        let int_val = |out: &HashMap<String, MetadataValue>, k: &str| match out.get(k) {
            Some(MetadataValue::Int(v)) => *v,
            other => panic!("expected Int for {k}, got {other:?}"),
        };

        assert_eq!(str_val(&out, "ImageJ"), "1.53c");
        assert_eq!(str_val(&out, "Unit"), "micron");
        assert_eq!(float_val(&out, "Spacing"), -0.5);
        // PhysicalSizeZ uses the absolute value (Java populateMetadataStoreImageJ).
        assert_eq!(float_val(&out, "PhysicalSizeZ"), 0.5);
        assert_eq!(float_val(&out, "Frame Interval"), 1.25);
        assert_eq!(float_val(&out, "TimeIncrement"), 1.25);
        assert_eq!(int_val(&out, "X Origin"), 12);
        assert_eq!(int_val(&out, "Y Origin"), 34);
        assert_eq!(str_val(&out, "Color mode"), "color");
        // images= / slices= / frames= / channels= only set ZCT sizes in Java
        // (oracle: no such global keys).
        assert!(!out.contains_key("images"));
        assert!(!out.contains_key("slices"));
        // parseCommentImageJ sets `description = ""` (Java oracle: <Description/>).
        assert_eq!(str_val(&out, "description"), "");
    }

    #[test]
    fn non_imagej_comment_is_not_treated_as_imagej() {
        assert!(!check_comment_imagej("MetaMorph foo"));
        assert!(!check_comment_imagej("<OME ...>"));
    }

    #[test]
    fn imagej_single_ifd_stack_recovers_contiguous_planes() {
        // ImageJ writes stacks over 4 GB with one IFD followed by all
        // pixel data (Java TiffReader creates fake IFDs for the rest).
        let planes: Vec<Vec<u8>> = (0..3u8)
            .map(|p| (0..6).map(|i| p * 10 + i).collect())
            .collect();
        let mut bytes = synthetic_tiff_chain(&[TinyIfdSpec {
            width: 3,
            height: 2,
            bits_per_sample: 8,
            samples_per_pixel: 1,
            photometric: 1,
            new_subfile_type: None,
            description: Some("ImageJ=1.54f\nimages=3\nslices=3\n"),
            color_map: None,
            pixels: planes[0].clone(),
        }]);
        bytes.extend_from_slice(&planes[1]);
        bytes.extend_from_slice(&planes[2]);
        // Trailing directories after the data must not become a plane.
        bytes.extend_from_slice(&[0xee; 8]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("imagej_big.tif");
        fs::write(&path, bytes).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        let meta = reader.metadata();
        assert_eq!((meta.image_count, meta.size_z, meta.size_t), (3, 3, 1));
        for (i, plane) in planes.iter().enumerate() {
            assert_eq!(&reader.open_bytes(i as u32).unwrap(), plane);
        }
        assert_eq!(
            reader.open_bytes_region(2, 1, 1, 2, 1).unwrap(),
            vec![24, 25]
        );
    }

    #[test]
    fn imagej_single_ifd_recovery_does_not_copy_imagej_metadata_per_plane() {
        // A >4 GB ImageJ stack often carries a large Info property in
        // tag 50839. Thousands of recovered planes must not each own a copy.
        let desc = b"ImageJ=1.54f\nimages=4\nslices=4\n\0";
        let meta = vec![0x55u8; 4096];
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 8);
        let entries = 12u16;
        let desc_offset = 8 + 2 + u32::from(entries) * 12 + 4;
        let meta_offset = desc_offset + desc.len() as u32;
        let pixel_offset = meta_offset + meta.len() as u32;
        push_u16_le(&mut data, entries);
        push_ifd_long(&mut data, tag::IMAGE_WIDTH, 3);
        push_ifd_long(&mut data, tag::IMAGE_LENGTH, 2);
        push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
        push_ifd_short(&mut data, tag::COMPRESSION, 1);
        push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
        push_ifd_ascii(
            &mut data,
            tag::IMAGE_DESCRIPTION,
            desc.len() as u32,
            desc_offset,
        );
        push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
        push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
        push_ifd_long(&mut data, tag::ROWS_PER_STRIP, 2);
        push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, 6);
        push_ifd_long(&mut data, 50838, meta.len() as u32);
        push_ifd_undefined(&mut data, 50839, &meta, meta_offset);
        push_u32_le(&mut data, 0);
        data.extend_from_slice(desc);
        data.extend_from_slice(&meta);
        data.extend((0..24u8).map(|i| i * 3));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("imagej_meta_big.tif");
        fs::write(&path, data).unwrap();

        let mut reader = TiffReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().image_count, 4);
        assert_eq!(reader.open_bytes(3).unwrap(), vec![54, 57, 60, 63, 66, 69]);
        let ifds = &reader.file.as_ref().unwrap().ifds;
        assert!(ifds[0].entries.contains_key(&50839));
        for ifd in &ifds[1..] {
            assert!(!ifd.entries.contains_key(&50838));
            assert!(!ifd.entries.contains_key(&50839));
        }
    }

    #[test]
    fn synthetic_jpeg2000_levels_are_not_physical_pyramid_directories() {
        // Three physical J2K levels, like a PyramidTiff/SVS file. Java
        // wrappers enumerate only `ifds`; subResolutionIFDs are separate.
        let pages: Vec<(u32, Vec<u8>)> = [(64u32, 4), (32, 3), (16, 2)]
            .into_iter()
            .map(|(size, resolutions)| {
                let data = (0..size * size).map(|i| (i % 251) as i32).collect();
                let component = openjp2::ImageComponent::new(size, size, 8, false, data).unwrap();
                let image =
                    openjp2::Image::new(size, size, openjp2::ColorSpace::Unknown, vec![component])
                        .unwrap();
                let encoder = openjp2::Encoder::new().resolutions(resolutions);
                (size, encoder.encode(&image).unwrap())
            })
            .collect();
        let mut data = Vec::new();
        data.extend_from_slice(b"II");
        push_u16_le(&mut data, 42);
        push_u32_le(&mut data, 0);
        let mut next_field = 4;
        for (size, codestream) in &pages {
            let pixel_offset = data.len() as u32;
            data.extend_from_slice(codestream);
            if data.len() % 2 == 1 {
                data.push(0);
            }
            let ifd = data.len() as u32;
            data[next_field..next_field + 4].copy_from_slice(&ifd.to_le_bytes());
            push_u16_le(&mut data, 9);
            push_ifd_long(&mut data, tag::IMAGE_WIDTH, *size);
            push_ifd_long(&mut data, tag::IMAGE_LENGTH, *size);
            push_ifd_short(&mut data, tag::BITS_PER_SAMPLE, 8);
            push_ifd_short(&mut data, tag::COMPRESSION, 33003);
            push_ifd_short(&mut data, tag::PHOTOMETRIC_INTERPRETATION, 1);
            push_ifd_long(&mut data, tag::STRIP_OFFSETS, pixel_offset);
            push_ifd_short(&mut data, tag::SAMPLES_PER_PIXEL, 1);
            push_ifd_long(&mut data, tag::ROWS_PER_STRIP, *size);
            push_ifd_long(&mut data, tag::STRIP_BYTE_COUNTS, codestream.len() as u32);
            next_field = data.len();
            push_u32_le(&mut data, 0);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyramid.tif");
        fs::write(&path, data).unwrap();

        let mut reader = TiffReader::new();
        reader.set_flattened_resolutions(false).unwrap();
        reader.set_id(&path).unwrap();
        // The generic reader still synthesizes levels for each page.
        assert!(!reader.synthetic_jpeg2000_ifds.is_empty());
        assert_eq!(reader.resolution_count(), 4);
        assert_eq!(reader.ifd_count(), 3);
        // PyramidTiffReader-style regrouping sees one core per physical IFD.
        reader.split_ifds_into_single_ifd_series_xyczt().unwrap();
        assert_eq!(reader.series_count(), 3);
        for (series, (size, _)) in pages.iter().enumerate() {
            reader.set_series(series).unwrap();
            assert_eq!(reader.resolution_count(), 1);
            assert_eq!(
                (reader.metadata().size_x, reader.metadata().size_y),
                (*size, *size)
            );
            assert_eq!(reader.open_bytes(0).unwrap().len(), (size * size) as usize);
        }
    }

    #[test]
    fn jpeg2000_layout_rejects_more_than_32_decomposition_levels() {
        for (levels, expected) in [(32u8, Some(32)), (33, None), (255, None)] {
            let stream = [0xff, 0x4f, 0xff, 0x52, 0, 8, 0, 0, 0, 1, 0, levels, 0, 0];
            let file = synthetic_jpeg2000_tiff(&stream, 8, 8);
            let mut parser = TiffParser::new(std::io::Cursor::new(file)).unwrap();
            let ifd = parser.read_ifds().unwrap().remove(0);
            let mut reader = BufReader::new(parser.reader);
            assert_eq!(
                jpeg2000_layout_from_tiff_ifd(&mut reader, &ifd)
                    .unwrap()
                    .map(|l| l.levels),
                expected
            );
        }
    }
}
