# bioformats-rs

A pure-Rust translation of [Bio-Formats](https://www.openmicroscopy.org/bio-formats/)
— a library for reading (and writing) scientific image formats used in microscopy, medical imaging, and astronomy.

The Bio-Formats translation tracks [`ome/bioformats`](https://github.com/ome/bioformats)
at commit [`06a96f3988b0c99b3846853006e34b5617c2b92b`](https://github.com/ome/bioformats/commit/06a96f3988b0c99b3846853006e34b5617c2b92b),
the revision in the local `java-bioformats/` reference checkout.
See the [upstream update record](audit/upstream-2026-12-20.md) and [reader corrections](audit/translation-fixes-2026-12-20.md) for translated changes and validation.

Native JPEG 2000 pyramid decoding requires `openjpeg2-pure-rs` 0.2.0. Until the release is available on crates.io, use the [local Cargo override](audit/translation-fixes-2026-12-20.md#jpeg-2000) with the matching decoder checkout.

For OME-Zarr datasets, use a dedicated array API such as [zarrs](https://crates.io/crates/zarrs).
The `zarr` feature and `OmeZarrReader` have been removed.

The internal Metakit table reader used for Volocity is translated from
`ome.metakit.MetakitReader` in
[`ome/ome-metakit`](https://github.com/ome/ome-metakit) at commit
`b8b3a629a6dd9bf422949f6b175b9e310ba6e252`.


* 2026-12-21: Version 0.2.0. Tracks Bio-Formats 9.0.0; uses `openjpeg2-pure-rs` 0.2; repeated parallel translation audits fixed TIFF/JPEG 2000 pyramids, codecs (CCITT, lossless and 12-bit JPEG, LZO, MS Video 1, Cinepak), whole-slide wrappers, DICOM and other readers, and JPEG 2000 crops now decode only the requested region. See [the audit log](audit/translation-round6-2026-12-21.md).
* 2026-12-20: Updated to Bio-Formats 9.0.0, including file reopening, DICOM tag providers, physical size scaling, SlideBook7 annotations, complex OBF samples and compressed tile access.
* 2026-10-26: Added incucyte support (experimental, not in upstream)
* 2026-10-26: Updated the Bio-Formats translation to `d54bf462e3`: channel targets, CellSens stacks and pyramid metadata, anatomical orientations, MINC/FDF handling, and Operetta paths.
* 2026-10-25: resolution translation error corrected
* 2026-10-02: Tecan spark file format retranslated
* 2026-08-14: Continued audit for ND2, fixed parity issues. also audit for several other file formats (blocked on test data for remaining ones)
* 2026-08-13: Broad audit: fixed metadata handling. Translation updated to track latest Bioformats at commit `d87eb853f0f8d1496aec29ace384cdc5b963096a`
* 2026-08-04: fixed error handling + speed regression
* 2026-07-15: Translated jpegxr, fixing a bug in it. Now using jpegxr-pure-rs instead as dependency
* 2026-07-12: For now assumed to be a feature complete translation, tested on real data. API added to also enable extraction of embedded tile raw data (e.g., to avoid lossy conversion)


## This is an LLM-mediated faithful (hopefully) translation, not the original code! 

Most users should probably first see if the existing original code works for them, unless they have reason otherwise. The original source
may have newer features and it has had more love in terms of fixing bugs. In fact, we aim to replicate bugs if they are present, for the
sake of reproducibility! (but then we might have added a few more in the process)

There are however cases when you might prefer this Rust version. We generally agree with [this manifesto](https://rewrites.bio/) but more specifically:
* We have had many issues with ensuring that our software works using existing containers (Docker, PodMan, Singularity). One size does not fit all and it eats our resources trying to keep up with every way of delivering software
* Common package managers do not work well. It was great when we had a few Linux distributions with stable procedures, but now there are just too many ecosystems (Homebrew, Conda). Conda has an NP-complete resolver which does not scale. Homebrew is only so-stable. And our dependencies in Python still break. These can no longer be considered professional serious options. Meanwhile, Cargo enables multiple versions of packages to be available, even within the same program(!)
* The future is the web. We deploy software in the web browser, and until now that has meant Javascript. This is a language where even the == operator is broken. Typescript is one step up, but a game changer is the ability to compile Rust code into webassembly, enabling performance and sharing of code with the backend. Translating code to Rust enables new ways of deployment and running code in the browser has especial benefits for science - researchers do not have deep pockets to run servers, so pushing compute to the user enables deployment that otherwise would be impossible
* Old CLI-based utilities are bad for the environment(!). A large amount of compute resources are spent creating and communicating via small files, which we can bypass by using code as libraries. Even better, we can avoid frequent reloading of databases by hoisting this stage, with up to 100x speedups in some cases. Less compute means faster compute and less electricity wasted
* LLM-mediated translations may actually be safer to use than the original code. This article shows that [running the same code on different operating systems can give somewhat different answers](https://doi.org/10.1038/nbt.3820). This is a gap that Rust+Cargo can reduce. Typesafe interfaces also reduce coding mistakes and error handling, as opposed to typical command-line scripting

But:

* **This approach should still be considered experimental**. The LLM technology is immature and has sharp corners. But there are opportunities to reap, and the genie is not going back into the bottle. This translation is as much aimed to learn how to improve the technology and get feedback on the results.
* Translations are not endorsed by the original authors unless otherwise noted. **Do not send bug reports to the original developers**. Use our Github issues page instead.
* **Do not overinterpret the benchmark reports**. They are used to help evaluate the translation. If you want improved performance, you generally have to use this code as a library, and use the additional tricks it offers. We generally accept performance losses in order to reduce our dependency issues
* **Check the original Github pages for information about the package**. This README is kept sparse on purpose. It is not meant to be the primary source of information
* **If you are the author of the original code and wish to move to Rust, you can obtain ownership of this repository and crate**. Until then, our commitment is to offer an as-faithful-as-possible translation of a snapshot of your code. If we find serious bugs, we will report them to you. Otherwise we will just replicate them, to ensure comparability across studies that claim to use package XYZ v.666. Think of this like a fancy Ubuntu .deb-package of your software - that is how we treat it

## Quick start

Incucyte S3 raw TIFFs and `.icarch` archive markers are supported by an
independently implemented reader (not a Java Bio-Formats translation). It
preserves native fluorescence, phase and auxiliary Seed streams, calibrated
pixel sizes, stage metadata, local timestamps and stored pyramids. See
[Incucyte grouping and validation](docs/incucyte.rst) for entry points,
stream layout and limitations.

```rust
use bioformats::{ImageReader, ImageWriter, ImageMetadata, PixelType};
use std::path::Path;

// --- Reading ---
let mut reader = ImageReader::open(Path::new("image.tif"))?;

let meta = reader.metadata();
println!("{}x{} px, {} planes, {:?}", meta.size_x, meta.size_y, meta.image_count, meta.pixel_type);

for i in 0..meta.image_count {
    let plane: Vec<u8> = reader.open_bytes(i)?;
    // plane is raw little-endian pixel data
}

// --- Writing ---
let mut meta = ImageMetadata::default();
meta.size_x = 512;
meta.size_y = 512;
meta.size_z = 10;
meta.image_count = 10;
meta.pixel_type = PixelType::Uint16;

let planes: Vec<Vec<u8>> = (0..10).map(|_| vec![0u8; 512 * 512 * 2]).collect();
ImageWriter::save(Path::new("output.tif"), &meta, &planes)?;
```

Readers that provide anatomical orientation metadata expose it through
`FormatReader::axis_orientations()` and `ImageReader::axis_orientations()`.
The result contains five optional `Orientation` values. The vocabulary and
`flip()` operation are exported as `AnatomicalOrientation`, `OrientationType`
and `OrientationTerm`. This metadata does not reorder pixel data; reader-specific
axis placement follows the translated Java behavior (see the update record).

## Supported formats

For canonical Bio-Formats format descriptions, extensions, and support ratings,
see the upstream
[Bio-Formats 8.5.0 supported formats table](https://bio-formats.readthedocs.io/en/v8.5.0/supported-formats.html).
The notes below only call out Rust-specific behavior, optional features, or
known deviations from the translated Bio-Formats behavior.

### Read + Write

Reader license per upstream Bio-Formats' own split
(`formats-bsd` vs `formats-gpl`); see [License](#license). "N/A" = no Bio-Formats
counterpart (Rust-only addition).

| Format | Extensions | License | Rust-specific notes |
|--------|-----------|:---:|-------|
| TIFF / OME-TIFF | `.tif` `.tiff` `.tf2` `.tf8` `.btf` `.ome.tif` `.ome.tiff` `.ome.tf2` `.ome.tf8` `.ome.btf` | BSD | Auto-dispatched `.ome.*` writes ordinary OME-TIFF; use `PyramidOmeTiffWriter` directly for pyramid output. |
| PNG | `.png` | BSD | |
| JPEG | `.jpg` `.jpeg` | BSD | |
| BMP | `.bmp` | BSD | |
| TGA | `.tga` | GPL | Read only; write is a Rust-only addition (no Java `TGAWriter`). |
| ICS / ICS2 | `.ics` | BSD | |
| MRC / CCP4 | `.mrc` `.mrcs` `.map` `.ccp4` | GPL | |
| FITS | `.fits` `.fit` `.fts` | BSD | |
| NRRD | `.nrrd` `.nhdr` | BSD | |
| MetaImage | `.mha` `.mhd` | N/A | Rust-only reader and writer. |
| JPEG 2000 | `.jp2` `.j2k` `.j2c` `.jpc` | BSD | Write support is behind the default-on `jpeg2000-write` feature and is limited to single 2D lossless planes with 1 or 3 integer components. |
| DICOM | `.dcm` | BSD | Writer emits unencapsulated planes. |
| PNM / PGM / PPM | `.pnm` `.pgm` `.ppm` `.pbm` `.pfm` | BSD | Read only for PGM (`PGMReader`); write is a Rust-only addition. |

Additional write-capable formats (read support listed elsewhere): OME-XML
(`.ome`, `.ome.xml`), APNG (`.apng`), AVI (`.avi`), EPS (`.eps`), QuickTime RAW
(`.mov`), CellH5 (`.ch5`), Java source image dumps (`.java`), and Vaa3D V3DRAW
(`.v3draw`).

### Read only

| Format | Extensions | License | Rust-specific notes |
|--------|-----------|:---:|-------|
| GIF | `.gif` | BSD | |
| WebP | `.webp` | N/A | Rust-only, via `image`. |
| OpenEXR | `.exr` | N/A | Rust-only, via `image`. |
| HDR / RGBE | `.hdr` `.rgbe` | N/A | Rust-only, via `image`. |
| DDS | `.dds` | N/A | Rust-only, via `image`. |
| Farbfeld | `.ff` | N/A | Rust-only, via `image`. |
| Leica LIF | `.lif` | GPL | |
| Nikon ND2 | `.nd2` | GPL | |
| Zeiss CZI | `.czi` | GPL | JPEG-XR uses the default-on `jpegxr` feature. |
| NIfTI-1 / Analyze 7.5 | `.nii` `.nii.gz` `.hdr` `.img` | GPL | |
| Zeiss LSM | `.lsm` | GPL | |
| Applied Precision DeltaVision | `.dv` `.r3d` | GPL | |
| Andor SIF | `.sif` | GPL | |
| Olympus FV1000 OIF | `.oif` | GPL | |
| Gatan DM3 / DM4 | `.dm3` `.dm4` | GPL | |
| Bio-Rad PIC | `.pic` | GPL | |
| Princeton SPE | `.spe` | GPL | |
| Norpix StreamPix | `.seq` | N/A | Rust-only reader; Bio-Formats' `.seq` reader is Image-Pro Sequence (GPL). |
| Hamamatsu DCIMG | `.dcimg` | GPL | |

## Translation status (all readers)

Current implementation work and validation limits are tracked in
[TOFIX.md](TOFIX.md), with evidence linked from [the audit index](AUDITLIST2.md).
Historical completed audits are archived rather than mixed into the active backlog.

The table below describes reader capabilities. A working read path does not
imply every proprietary variant has a real-file Java comparison; consult the
format-specific verification records for that scope.

- ✅ **Implemented** — the common read path is implemented.
- 🟡 **Partial** — user-visible codec, payload, metadata, or optional-feature gap
  remains.
- ⛔ **Stub** — detection only; `set_id` returns `UnsupportedFormat` (the format
  is proprietary/undocumented or needs a decoder/container parser not yet ported).

Readers with **no Bio-Formats counterpart** are *added code*, not translations,
so they are not rated here — see
[Added (non-upstream) readers](#added-non-upstream-readers) for that list.

The **License** column below reflects upstream Bio-Formats' own `formats-bsd`
vs `formats-gpl` split (see [License](#license)); "N/A" means no Bio-Formats
counterpart. Rows combining several readers list each license once.

### Standard image formats

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| TIFF / BigTIFF / OME-TIFF | `.tif` `.tiff` `.btf` `.tf8` | ✅ | BSD | Zstd and JP2 tile paths are implemented. |
| PNG | `.png` | ✅ | BSD | APNG is routed separately. |
| JPEG | `.jpg` `.jpeg` | ✅ | BSD | |
| BMP | `.bmp` | ✅ | BSD | |
| PCX | `.pcx` | ✅ | BSD | |
| Imagic-5 | `.hed` `.img` | ✅ | GPL | |
| TGA | `.tga` `.tpic` | ✅ | GPL | |
| GIF | `.gif` | ✅ | BSD | |
| WebP / OpenEXR / HDR / DDS / Farbfeld / PNM | `.webp` `.exr` `.hdr` `.dds` `.ff` `.pnm` `.pgm` `.ppm` `.pbm` `.pfm` | ✅ | BSD / N/A | PNM/PGM is BSD (`PGMReader`); the rest are Rust-only additions via `image`. |
| JPEG 2000 / JPX | `.jp2` `.j2k` `.j2c` `.jpc` `.jpx` | ✅ | BSD / GPL | JPEG 2000 (`.jp2`/`.j2k`) is BSD; JPX is GPL. |
| EPS / PostScript | `.eps` `.epsi` `.ps` | ✅ | BSD | |
| Photoshop PSD/PSB | `.psd` `.psb` | ✅ | GPL | |
| Khoros VIFF | `.xv` `.viff` | ✅ | GPL | |
| Apple PICT | `.pict` `.pct` | ✅ | BSD | |
| ZIP container | `.zip` | ✅ | BSD | |
| FilePattern dataset | `.pattern` | ✅ | BSD | |
| APNG | `.apng` | ✅ | BSD | |
| MNG | `.mng` | ✅ | BSD | |
| AVI (video) | `.avi` | ✅ | BSD | |
| QuickTime MOV/QT | `.mov` `.qt` | ✅ | BSD | Modern platform codecs are listed under missing external codecs. |
| Fake (test format) | `.fake` | ✅ | BSD | Test-only format. |

### Microscopy acquisition containers

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| Zeiss ZVI | `.zvi` | ✅ | GPL | |
| Zeiss XRM/TXRM | `.xrm` `.txrm` `.txm` | ✅ | GPL | |
| OME-XML | `.ome` | ✅ | BSD | |
| Zeiss LSM | `.lsm` | ✅ | GPL | |
| Olympus FV1000 OIF/OIB | `.oif` `.oib` | ✅ | GPL | |
| Leica LOF | `.lof` | ✅ | GPL | Synthetic coverage for padded rows, short planes and RGB ordering. |
| Leica LEI | `.lei` | ✅ | GPL | |
| Leica TCS | `.xml` | ✅ | GPL | |
| MicroManager | `metadata.txt` `.json` | ✅ | BSD | |
| Visitech | `.xys` `.html` | ✅ | GPL | |
| Zeiss CZI | `.czi` | ✅ | GPL | JPEG-XR via default-on `jpegxr` feature. |
| Nikon ND2 | `.nd2` | ✅ | GPL | |
| Prairie View | `.xml` `.cfg` `.env` `.tif` | ✅ | GPL | |
| MetaMorph STK | `.stk` `.nd` | ✅ | GPL | |
| Leica XLEF | `.xlef` `.xlif` `.lms` | ✅ | GPL | Compressed/internal LMS Memory blocks return `UnsupportedFormat`. |
| Imaris IMS | `.ims` | ✅ | GPL | |
| Leica LIF | `.lif` | ✅ | GPL | |
| Volocity | `.mvd2` `.aisf` `.aiix` `.dat` `.atsf` | ✅ | GPL | Proprietary fixture-complete validation remains dataset-limited. |

### High-content screening (HCS)

All readers in this category are GPL upstream.

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| PerkinElmer FLEX | `.flex` `.mea` `.res` | ✅ | GPL | |
| InCell (GE) | `.xdce` `.xml` | ✅ | GPL | |
| PerkinElmer UltraVIEW | `.htm` `.tim` `.csv` `.zpo` | ✅ | GPL | |
| MIAS (Maia Scientific) | `.tif` | ✅ | GPL | |
| Operetta / Columbus / InCell3000 / RCPNL | `.xml` `.rcpnl` `.frm` | ✅ | GPL | |
| ScanR / CellVoyager / BD Pathway | `.xml` `.mlf` `.exp` | ✅ | GPL | |
| Tecan plate ASCII | `.asc` | ✅ | GPL | |
| Yokogawa CV7000/8000 | `.wpi` `.mlf` `.mrf` | ✅ | GPL | |
| MetaXpress | `.htd` `.tif` | ✅ | GPL | |
| SimplePCI / Trestle / Mikroscan / Ionpath MIBI / MIAS TIFFs | `.tif` | ✅ | GPL | |
| TissueFAXS | `.aqproj` `.tfcyto` | ✅ | GPL | Optional `tissuefaxs` feature, enabled by default. |
| Cellomics | `.c01` `.dib` | ✅ | GPL | |
| CellWorX | `.htd` `.pnl` | ✅ | GPL | |

### Whole-slide / pyramidal TIFF

All readers in this category are GPL upstream (or, for the two Rust-only TIFF
wrappers below, live in the same GPL-gated `tiff_wrappers` module).

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| Aperio SVS (+ generic WSI) | `.svs` `.ndpi` `.scn` `.vsi` `.afi` | ✅ | GPL | |
| Hamamatsu NDPI | `.ndpi` | ✅ | GPL | |
| Nikon NIS / FEI / Olympus SIS / Improvision / Zeiss ApoTome / Fluoview / Molecular Devices TIFFs | `.tif` `.tiff` | ✅ | GPL | Zeiss ApoTome and Molecular Devices wrappers are Rust-only additions. |
| Leica SCN | `.scn` | ✅ | GPL | |
| Ventana/Roche BIF | `.bif` | ✅ | GPL | |
| Hamamatsu NDPIS | `.ndpis` | ✅ | GPL | |
| Olympus cellSens VSI | `.vsi` | ✅ | GPL | |

### Vendor microscopy & cameras

All readers in this category are GPL upstream.

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| Applied Precision DeltaVision | `.dv` `.r3d` | ✅ | GPL | |
| Gatan DM3/DM4 | `.dm3` `.dm4` | ✅ | GPL | |
| Bio-Rad PIC | `.pic` | ✅ | GPL | |
| IPLab | `.ipl` `.ipm` | ✅ | GPL | |
| Bio-Rad GEL | `.1sc` | ✅ | GPL | |
| Li-Cor L2D | `.l2d` `.scn` | ✅ | GPL | |
| PCO-RAW | `.pcoraw` `.rec` | ✅ | GPL | `.rec` companion metadata is optional. |
| Openlab Raw | `.raw` | ✅ | GPL | |
| SM-Camera | `.smc` | ✅ | GPL | |
| Andor SIF | `.sif` | ✅ | GPL | |
| Princeton SPE | `.spe` | ✅ | GPL | |
| Gatan DM2 | `.dm2` | ✅ | GPL | |
| Lab Imaging LIM | `.lim` | ✅ | GPL | |
| Hasselblad Imacon / Image-Pro IPW | `.fff` `.ipw` | ✅ | GPL | |
| Hamamatsu DCIMG | `.dcimg` | ✅ | GPL | v0 legacy fallback is Rust-only extra. |
| TillVision | `.vws` `.pst` | ✅ | GPL | |
| Canon RAW / Minolta MRW / DNG (CFA) | `.cr2` `.crw` `.mrw` `.dng` | ✅ | GPL | |
| Photoshop / QPTIFF / NIS TIFF wrappers | `.tif` `.qptiff` `.nif` | ✅ | GPL | |
| Hamamatsu VMS/VMU | `.vms` `.vmu` | ✅ | GPL | |

### Medical, volumetric & astronomy

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| MRC / CCP4 | `.mrc` `.mrcs` `.ccp4` `.map` `.rec` | ✅ | GPL | |
| NIfTI-1 / Analyze 7.5 | `.nii` `.nii.gz` `.hdr` `.img` | ✅ | GPL | |
| ICS / ICS2 | `.ics` | ✅ | BSD | |
| Siemens Inveon | `.hdr` (+`.img`) | ✅ | GPL | |
| POV-Ray DF3 | `.df3` | ✅ | GPL | |
| SBIG astronomy | `.fts` | ✅ | GPL | |
| FITS | `.fits` `.fit` `.fts` | ✅ | BSD | |
| NRRD | `.nrrd` `.nhdr` | ✅ | BSD | |
| DICOM | `.dcm` `.dicom` `.dic` | ✅ | BSD | |
| ECAT7 PET | `.v` | ✅ | GPL | |
| Varian FDF | `.fdf` | ✅ | GPL | |
| Molecular Dynamics GEL | `.gel` | ✅ | GPL | |
| Kodak BIP | `.bip` | ✅ | GPL | |
| MINC | `.mnc` | ✅ | GPL | Classic MINC-1 uses a pure-Rust NetCDF-3 parser. |
| PDS (planetary) | `.pds` | ✅ | GPL | |
| Photon Dynamics | `.hdr` `.img` `.pds` | ✅ | N/A | Rust-only reader (no Bio-Formats counterpart). |

### Electron / scanning-probe / AFM microscopy

All readers in this category are GPL upstream.

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| FEI/Philips XL SEM | `.img` | ✅ | GPL | |
| Alicona AL3D | `.al3d` | ✅ | GPL | Synthetic depth and texture tests. |
| INRIMAGE-4 | `.inr` | ✅ | GPL | |
| Veeco/Nanoscope AFM | `.afm` | ✅ | GPL | |
| Seiko / UBM / VG SAM / WA-Top SPM | `.xqd` `.pr3` `.dti` `.wat` | ✅ | GPL | |
| Unisoku STM/AFM | `.hdr` `.dat` | ✅ | GPL | |
| JPK AFM | `.jpk` | ✅ | GPL | |
| GE MicroCT VFF | `.vff` | ✅ | GPL | |
| Scanco AIM/ISQ micro-CT | `.aim` `.isq` | ✅ | GPL | |
| Zeiss TIFF SEM | `.tif` | ✅ | GPL | |
| Hitachi SEM | `.txt` | ✅ | GPL | |
| LEO/Zeiss SEM | `.tif` | ✅ | GPL | |
| RHK SPM | `.sm2` `.sm3` `.sm4` | ✅ | GPL | |
| TopoMetrix AFM | `.tfr` `.zfr` | ✅ | GPL | Byte probe is extra Rust support. |
| IMOD mesh | `.mod` | ✅ | GPL | |
| JEOL | `.dat` `.img` `.par` | ✅ | GPL | |
| Zeiss LMS (LMSFile) | `.lms` | ✅ | GPL | |
| Quesant AFM | `.afm` | ✅ | GPL | |

### FLIM / lifetime / flow / HDF5

| Format | Extensions | Status | License | Rust-specific notes |
|--------|-----------|:------:|:---:|-------|
| Lambert LI-FLIM | `.fli` | ✅ | GPL | |
| Becker & Hickl SDT/SPC | `.sdt` `.spc` | ✅ | GPL | |
| Amira/Avizo Mesh | `.am` `.amiramesh` | ✅ | GPL | |
| Spider EM | `.spi` `.xmp` | ✅ | GPL | |
| Amnis FlowSight CIF | `.cif` | ✅ | BSD | |
| CellH5 | `.ch5` | ✅ | BSD | |
| Aperio AFI / Bio-Rad SCN | `.afi` `.scn` | ✅ | GPL | |
| Imaris TIFF / SlideBook TIFF | `.ims` `.tif` | ✅ | GPL | |
| BigDataViewer | `.h5` | ✅ | BSD | |
| Olympus OIR / Volocity clipping | `.oir` `.acff` | ✅ | GPL | |
| Imspector OBF/MSR | `.obf` `.msr` | ✅ | GPL / BSD | Imspector `.msr` is GPL; Bio-Formats-style OBF is BSD, handled separately by `ObfReader`. |
| Amnis IM3 | `.im3` | ✅ | BSD | |
| SlideBook 7 | `.sld` `.sldy` `.sldyz` | ✅ | BSD | |
| iVision IPM | `.ipm` | ✅ | GPL | |

Various no-Java-reference camera/SPM readers remain best-effort extensions; when
native layout is unknown they return `UnsupportedFormat` instead of guessed
metadata.

### Added (non-upstream) readers

These readers have **no counterpart in Bio-Formats** — they are *added code*,
written for this crate (or ported from a separate project), **not translations**
of a Bio-Formats reader. They are listed separately because there is no Java
reader to be faithful to; confidence comes from local synthetic tests, optional
real fixtures, or the wrapped upstream library.

None of these are part of the upstream BSD/GPL split (License = N/A).
A few are only compiled under the `gpl` feature because
they happen to live in a file whose other readers are GPL (noted below).

| Reader | Extensions | License | Validation | Note |
|--------|-----------|:---:|------------|------|
| FEI SER | `.ser` | N/A | Synthetic 2D series tests with both offset widths. | Requires the `gpl` feature. |
| MetaImage (ITK) | `.mha` `.mhd` | N/A | Synthetic round-trip plus optional real fixture. | ITK/MetaIO volume. |
| OpenSlide | `.mrxs` | N/A | Covered by OpenSlide and optional local feature tests. | Wraps the OpenSlide library (itself LGPL-2.1) only as a fallback for MRXS. Overlapping OpenSlide formats such as BIF, CZI, DICOM, NDPI, SCN, SVS, TIFF, and VMS/VMU are intentionally handled by native bioformats-rs readers first because they provide fuller Bio-Formats metadata and format semantics. |
| SimFCS | `.b64` `.r64` `.i64` | N/A | Synthetic raw and compressed tests. | Legacy raw frames, dimensioned B64 and zlib-compressed R64/I64. |
| Norpix StreamPix | `.seq` | N/A | Synthetic ASCII and UTF-16LE headers, timestamps and pixels. | Bio-Formats' `SEQReader` is unrelated Image-Pro Sequence (GPL). Only compiled under `gpl`: lives alongside GPL readers in `formats::gpl::norpix`. |
| PCO B16 | `.b16` | N/A | Synthetic header and pixel tests. | Raw uint16 PCO camera files with fixed or variable headers. Only compiled under `gpl`: lives alongside GPL readers in `formats::gpl::camera2`. |
| PicoQuant PTU/PHU | `.ptu` `.phu` `.pqres` | N/A | Synthetic metadata and raster tests including PicoHarp T3. T2 is metadata only. | Set `BIOFORMATS_RS_PICOQUANT_FIXTURE` for local PTU/PQRes coverage. Only compiled under `gpl`: lives alongside GPL readers in `formats::gpl::spm`. |

## API overview

### `ImageReader` — auto-detecting reader

Format is detected automatically from magic bytes first, then file extension.

```rust
use bioformats::ImageReader;

let mut reader = ImageReader::open(path)?;

// Multi-series files (e.g. LIF containers with multiple acquisitions)
for s in 0..reader.series_count() {
    reader.set_series(s)?;
    let meta = reader.metadata();
    println!("Series {}: {}x{}", s, meta.size_x, meta.size_y);
}

// Read a sub-region (avoids loading the entire plane)
let tile = reader.open_bytes_region(
    /*plane*/ 0,
    /*x*/ 128, /*y*/ 128, /*w*/ 64, /*h*/ 64,
)?;

// Pyramid levels (where supported, e.g. tiled TIFF)
println!("{} resolution levels", reader.resolution_count());
reader.set_resolution(1)?; // switch to half-resolution
```

### Reopening files and reading compressed tiles

Use `close_file()` on `ImageReader` or `Memoizer` to release file handles while
keeping metadata and the selected series and resolution. Call `reopen_file()`
before reading again. Reopening can reparse metadata.

For the active resolution, `tile_grid(plane)` reports the grid and codec.
Use `tile_bounding_box(plane, col, row)` for the tile origin and dimensions,
including shifted CellSens grids. `open_compressed_bytes(plane, col, row)`
returns `Ok(None)` for a missing tile. The `open_compressed_bytes_into` variant
leaves the caller's buffer unchanged in that case. Rust excludes neighboring payloads and
DICOM delimiters that some Java 9.0.0 readers include. See the [translation
audit](audit/translation-review-9.0.0.md) for verified differences. Use the
extraction API below for source block ranges.

### Lossless access to compressed source blocks

Some formats store each tile or frame as an already-compressed JPEG,
JPEG 2000, or JPEG-XR payload. For those readers, `ImageReader` can expose the
original compressed bytes without decoding pixels and re-encoding them. Readers
that cannot provide a clean source block return `NotSupported`.

```rust
use bioformats::{
    CompressedBytes, CompressedExtractionSupport, CompressedTileMode, ImageReader,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

let mut reader = ImageReader::open(path)?;

match reader.compressed_level_info(/*plane*/ 0, /*level*/ 0)? {
    CompressedExtractionSupport::Supported(info) => {
        println!(
            "{}x{} source blocks, codec {:?}",
            info.tiles_across, info.tiles_down, info.codec
        );
    }
    CompressedExtractionSupport::NotSupported { reason } => {
        println!("compressed source extraction is not available: {reason}");
    }
}

let tile = reader.read_compressed_tile(
    /*plane*/ 0,
    /*level*/ 0,
    /*col*/ 0,
    /*row*/ 0,
    &[CompressedTileMode::OriginalBytes],
)?;

let mut out = File::create("crop.jpg")?;
match tile.bytes {
    CompressedBytes::Owned(bytes) => out.write_all(&bytes)?,
    CompressedBytes::FileRange { path, offset, length } => {
        let mut input = File::open(path)?;
        input.seek(SeekFrom::Start(offset))?;
        let mut bytes = vec![0; length as usize];
        input.read_exact(&mut bytes)?;
        out.write_all(&bytes)?;
    }
    CompressedBytes::FileRanges { ranges } => {
        for range in ranges {
            let mut input = File::open(range.path)?;
            input.seek(SeekFrom::Start(range.offset))?;
            let mut bytes = vec![0; range.length as usize];
            input.read_exact(&mut bytes)?;
            out.write_all(&bytes)?;
        }
    }
}
```

`CompressedTileMode::OriginalBytes` means the returned payload is the exact
source compressed stream. `CompressedTileMode::DerivedLosslessJpeg` is used when
the reader can build a standalone JPEG stream from source JPEG tables and tile
bytes without pixel-domain decode/recompress.

Current implementations include TIFF/OME-TIFF and TIFF wrappers such as SVS,
NDPI and SCN, DICOM encapsulated JPEG/JPEG 2000, AVI Motion-JPEG, QuickTime
plain JPEG samples, Norpix SEQ JPEG frames, Zeiss CZI JPEG/JPEG-XR subblocks,
Nikon ND2 JPEG 2000 frames, and cellSens/ETS JPEG/JPEG 2000 chunks.

There is also a complete example that extracts one compressed JPEG tile without
loss:

```bash
cargo run --example lossless_jpeg_crop -- <input> <output.jpg> [plane] [level] [col] [row]
```

### `ImageMetadata`

```rust
pub struct ImageMetadata {
    pub size_x: u32,            // width in pixels
    pub size_y: u32,            // height in pixels
    pub size_z: u32,            // number of Z planes
    pub size_c: u32,            // number of channels
    pub size_t: u32,            // number of time points
    pub pixel_type: PixelType,  // Int8/Uint8/Int16/Uint16/Int32/Uint32/Float32/Float64/Bit
    pub bits_per_pixel: u8,
    pub image_count: u32,       // total planes = size_z * size_c * size_t
    pub dimension_order: DimensionOrder,
    pub is_rgb: bool,
    pub is_interleaved: bool,   // RGBRGB… vs RRR…GGG…BBB…
    pub is_indexed: bool,       // palette image
    pub is_little_endian: bool,
    pub resolution_count: u32,
    pub series_metadata: HashMap<String, MetadataValue>, // format-specific key/values
    pub lookup_table: Option<LookupTable>,
}
```

### `ImageWriter` — auto-detecting writer

```rust
use bioformats::{ImageWriter, ImageMetadata, PixelType};

// One-shot convenience
ImageWriter::save(path, &meta, &planes)?;

// Streaming (for large Z-stacks)
let mut w = ImageWriter::open(path, &meta)?;
for (i, plane) in planes.iter().enumerate() {
    w.save_bytes(i as u32, plane)?;
}
w.close()?;
```

### Format-specific writers

Access compression options through the crate-level types:

```rust
use bioformats::{FormatWriter, TiffWriter, WriteCompression};

let mut writer = TiffWriter::new().with_compression(WriteCompression::Deflate);
writer.set_metadata(&meta)?;
writer.set_id(Path::new("compressed.tif"))?;
writer.save_bytes(0, &plane_data)?;
writer.close()?;
```

### `FormatReader` trait

Implement this to add a new format:

Only non-default methods are shown below; resolution, LUT, metadata-options,
thumbnail-series, and `ome_metadata()` hooks have default implementations.

```rust
use bioformats::{FormatReader, ImageMetadata, Result};
use std::path::Path;

struct MyReader { /* ... */ }

impl FormatReader for MyReader {
    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool { /* magic check */ }
    fn is_this_type_by_name(&self, path: &Path) -> bool { /* extension check */ }
    fn set_id(&mut self, path: &Path) -> Result<()> { /* parse header */ }
    fn close(&mut self) -> Result<()> { Ok(()) }
    fn series_count(&self) -> usize { 1 }
    fn set_series(&mut self, _: usize) -> Result<()> { Ok(()) }
    fn series(&self) -> usize { 0 }
    fn metadata(&self) -> &ImageMetadata { &self.meta }
    fn open_bytes(&mut self, plane: u32) -> Result<Vec<u8>> { /* read pixels */ }
    fn open_bytes_region(&mut self, plane: u32, x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> { /* crop */ }
    fn open_thumb_bytes(&mut self, plane: u32) -> Result<Vec<u8>> { /* small preview */ }
}
```


## Pixel data layout

`open_bytes` returns a flat `Vec<u8>` containing raw pixel samples, row-major (top-left origin), with the following conventions:

- **Multi-byte samples** (16-bit, 32-bit, float): little-endian byte order (except FITS, which is big-endian as per the standard)
- **Interleaved RGB** (`is_interleaved = true`): `R G B R G B …`
- **Planar multi-channel** (`is_interleaved = false`): all of channel 0, then all of channel 1, …
- **Palette images** (`is_indexed = true`): each byte is a colour-map index; the table is in `meta.lookup_table`

```rust
let meta = reader.metadata();
let bps = meta.pixel_type.bytes_per_sample(); // bytes per sample
let row_bytes = meta.size_x as usize * meta.size_c as usize * bps;
let plane = reader.open_bytes(0)?;
assert_eq!(plane.len(), meta.size_y as usize * row_bytes);
```

## Validation limits and codec availability

The [current parity ledger](TOFIX.md) distinguishes implementation work from
real-fixture evidence. ND2 has bounded comparisons across 62 files; native
SlideBook, LEI and Zeiss MDB variants still have limited real-project coverage.
Synthetic tests and source comparisons cover the implemented edge cases.

LIF, ND2 and CZI writing are not implemented here and are also absent from the
reference Bio-Formats writer list. Adding those writers would be new functionality.
Pyramid OME-TIFF writing is available through `PyramidOmeTiffWriter`; automatic
`ImageWriter` dispatch intentionally writes ordinary OME-TIFF for `.ome.*` suffixes.

### Missing external codecs

A few pixel formats are **not stubs by choice** — they require a codec for
which there is no pure-Rust decoder in this tree, and which upstream Java
Bio-Formats itself decodes by delegating to native/platform libraries
(QuickTime/Java ImageIO). Metadata for these files is still read; only the pixel
decode is unavailable. Wiring a Rust codec crate for each would close the gap:

| Codec | Used by | Status |
| --- | --- | --- |
| **H.264 / AVC** (`avc1`, `h264`, …) | QuickTime `.mov` | no Rust decoder; metadata-only |
| **H.265 / HEVC** (`hvc1`, `hev1`) | QuickTime `.mov` | no Rust decoder; metadata-only |
| **Apple ProRes** (`apch`, `apcn`, …) | QuickTime `.mov` | no Rust decoder; metadata-only |
| **Motion JPEG 2000** (`mjp2`, `mj2k`) | QuickTime `.mov` | no Rust decoder; metadata-only |
| **DV** (`dvcp`, `dv25`, …) | QuickTime `.mov` | no Rust decoder; metadata-only |
Codecs that **are** implemented without native/platform video decoders include:
LZW, PackBits, Deflate/zlib, Zstd, LZ4, JPEG (baseline), JPEG 2000 (JP2/J2K),
JPEG-XR (default-on `jpegxr` feature), Cinepak, Apple RLE/Animation, PNG, and
the standard TIFF compressions.

On the **write** side, **JPEG 2000 writing** (`.jp2`/`.j2k`) is now supported via
the pure-Rust `openjp2` encoder. The `Jpeg2000Writer` emits lossless JP2
(matching Java `JPEG2000Writer`'s `irreversible = 0` semantics) for single 2D
planes with 1 (grayscale) or 3 (RGB) integer components. The QuickTime writer
(`.mov`) still writes the uncompressed/RAW codec only; the lossy QuickTime codecs
(Cinepak/Animation/Motion-JPEG/etc.) need encoders.

### Performance

The Java parity tests accept `BIOFORMATS_RS_JAVA_PARITY_JAR=/path/to/reference.jar`
to select a reference build; otherwise they use the bundled `bioformats_package.jar`.

For broad translation audits, use the subset comparison harness. It runs Java
Bio-Formats and bioformats-rs against the same centered crop from the first N
planes of each series, records average open+subset-read time, and captures peak
RSS with `/usr/bin/time`:

```bash
bench/compare_subset.sh --warmup 2 --measure 5 --planes 1 --region 256x256 \
  --find-testdata
```

Outputs, including the Markdown result table, are written under `bench/target/`:

- `bench/target/subset-comparison.csv`
- `bench/target/subset-comparison.md`

You can pass explicit files or a newline-delimited manifest instead of
`--find-testdata`:

```bash
bench/compare_subset.sh --manifest fixtures-to-benchmark.txt
bench/compare_subset.sh test/tubhiswt_C0.ome.tif testdata/nd2/BF007.nd2
```

The reported timing excludes process startup inside each harness. RSS is measured
around the whole harness process, so Java RSS includes JVM overhead.

Original benchmark baseline: Java Bio-Formats/Open Microscopy tooling via `bioformats_package.jar` and public Open Microscopy images; this README/scripts do not currently state an exact jar version.

#### JPEG 2000 ETS Real-Data Check

Focused CellSens/VSI benchmark for the JPEG 2000 ETS tile path added on
2026-08-15:

```bash
bench/compare_subset.sh --warmup 1 --measure 3 --planes 1 --region 256x256 \
  --timeout 600 --manifest bench/manifests/jpeg2000-ets-realdata.paths \
  --out bench/target/jpeg2000-ets-realdata.csv \
  --markdown bench/target/jpeg2000-ets-realdata.md
```

The manifest currently covers confirmed real VSI files backed by ETS JPEG 2000
tiles: the large Joda issue fixture under `/big/henriksson/ome_images/from_joda`
and the smaller repository VSI fixture. Add standalone JP2/J2K or
JPEG-2000-compressed TIFF rows here when comparable real fixtures are available.

| Format | Path | Java status | Rust status | Java ms | Rust ms | Rust speedup | Java RSS KiB | Rust RSS KiB | RSS ratio | Bytes J/R | Planes J/R |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| vsi | `/big/henriksson/ome_images/from_joda/haut/Image_045_M5_MEV_Sk3_Zstack_40x_decon.vsi` | ok | ok | 870.139 | 314.992 | 2.762 | 954992 | 18016 | 53.008 | 3099648/3099648 | 21/21 |
| vsi | `testdata/vsi/HN 485 HNSCC APOBEC3A-1.1000.vsi` | ok | ok | 124.509 | 47.949 | 2.597 | 264944 | 14236 | 18.611 | 1648128/1648128 | 9/9 |

`Rust speedup` and `RSS ratio` are Java divided by Rust. Values below `1.0x`
mean Rust was slower or used more RSS for that row.

#### Open Microscopy Corpus Screening

Latest sampled real-data speed/RSS screening command:

```bash
BIOFORMATS_RS_OME_IMAGES_WARMUP=0 BIOFORMATS_RS_OME_IMAGES_MEASURE=1 BIOFORMATS_RS_OME_IMAGES_TIMEOUT=30 scripts/run_ome_images_conformance.sh --bench-only
```

2026-07-14 rerun note: the benchmark subcrate rebuild is currently blocked by
workspace metadata, so the rerun used the already-built Java and Rust subset
harnesses directly over the generated Open Microscopy manifest. Across 83 sampled
files, 74 Java/Rust rows were comparable; the arithmetic mean Java/Rust speedup
was 44.43x and the arithmetic mean Rust/Java RSS ratio was 0.15. The raw rerun
rows are recorded in the presentation tracker as `benchmarks/bioformats-rs.tsv`.

The full sweep output is `bench/target/ome-images-subset.csv`. The ICS rows
below use the post-fix focused rerun in `bench/target/ics-after-region.csv`.
TIFF-region-fast-path follow-up rows use focused reruns under
`bench/target/*-region-fastpath.{csv,md}`.
The Zeiss-CZI row uses the post-JPEG-XR-decoder focused rerun in
`bench/target/czi-jpegxr-rerun.md`.
The HDF5-backed BDV, CellH5, and Imaris-IMS rows use the focused benchmark
output in `bench/target/hdf5-readers-0310.md`; the HDF5 dependency is crates.io
`hdf5-pure-rust` 0.3.10 with its `lz4` feature enabled.
`Worst speedup J/R` and `Worst RSS J/R` are Java divided by Rust, so values
below `1.0x` mean Rust was slower or used more RSS for that comparable row.

| Device / folder | Files | Comparable | Java ms max | Rust ms max | Worst speedup J/R | Java RSS max KiB | Rust RSS max KiB | Worst RSS J/R | Notes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---|
| AmiraMesh | 2 | 2 | 511.4 | 10.5 | 33.66x | 120516 | 16640 | 5.29x | - |
| BDV | 2 | 2 | 1304.3 | 202.6 | 5.76x | 218228 | 14720 | 9.61x | - |
| CV7000 | 2 | 1 | 683.5 | 109.1 | 6.26x | 180664 | 10560 | 17.11x | One XML sidecar rejected by both. |
| CellH5 | 2 | 2 | 1540.5 | 214.3 | 7.19x | 196192 | 9600 | 19.19x | - |
| CellSens | 2 | 2 | 2209.9 | 1517.0 | 1.42x | 327452 | 123864 | 1.94x | - |
| DCIMG | 2 | 2 | 473.7 | 5.8 | 71.02x | 116152 | 13520 | 8.57x | - |
| DICOM | 2 | 2 | 726.1 | 12.3 | 44.78x | 146424 | 9920 | 14.36x | - |
| DNG | 1 | 1 | 770.0 | 183.3 | 4.20x | 185608 | 52080 | 3.56x | Focused region rerun using raw.pixls Canon PowerShot A410 DNG; Java routes it through NikonReader. |
| DV | 2 | 2 | 407.8 | 6.9 | 58.38x | 98224 | 12160 | 8.03x | - |
| Flex | 2 | 2 | 172124.4 | 90828.5 | 1.90x | 230432 | 12160 | 18.95x | Focused TIFF-region fast-path rerun; first file reads 96 planes. |
| Gatan | 2 | 2 | 555.4 | 14.6 | 36.61x | 114572 | 11200 | 10.18x | - |
| HCS | 2 | 2 | 705.4 | 420.0 | 1.68x | 183028 | 25280 | 7.16x | - |
| Hamamatsu-NDPI | 2 | 2 | 7059.3 | 4672.4 | 1.51x | 624488 | 150256 | 4.16x | - |
| Hamamatsu-VMS | 2 | 2 | 10689.9 | 1257.8 | 4.25x | 710084 | 636776 | 1.10x | - |
| ICS | 2 | 2 | 434.8 | 2.5 | 165.73x | 122840 | 8320 | 12.31x | Direct uncompressed row-window reads. |
| Imaris-IMS | 2 | 2 | 583.3 | 104.3 | 5.40x | 145264 | 12480 | 11.64x | Java reports shorter byte counts on the LZ4 fixtures. |
| InCell2000 | 2 | 2 | 1247.6 | 21.2 | 42.55x | 180012 | 9600 | 18.75x | Focused TIFF-region fast-path rerun. |
| InCell3000 | 2 | 2 | 565.0 | 5.7 | 99.97x | 88564 | 10560 | 8.37x | Focused BMP control rerun; not a TIFF-fast-path fixture. |
| KLB | 2 | 2 | 440.7 | 311.8 | 1.24x | 123712 | 19364 | 5.34x | - |
| LEO | 2 | 2 | 2489.3 | 131.7 | 12.35x | 126044 | 11984 | 10.11x | Focused TIFF-region fast-path rerun. |
| Leica-LIF | 2 | 2 | 1421.1 | 128.1 | 11.09x | 259828 | 49024 | 5.30x | - |
| Leica-SCN | 2 | 2 | 5015.1 | 115.4 | 14.48x | 237488 | 12356 | 17.25x | - |
| Leica-XLEF | 3 | 3 | 3909.0 | 1321.0 | 2.72x | 569516 | 144960 | 3.93x | - |
| MetaXpress | 1 | 1 | 93378.3 | 27581.2 | 3.39x | 458476 | 16640 | 27.55x | Focused TIFF-region fast-path rerun for idr0005; second HTD did not complete cleanly. |
| Metamorph | 2 | 2 | 8400.3 | 340.3 | 13.09x | 193684 | 13444 | 13.34x | Focused TIFF-region fast-path rerun. |
| Micro-Manager | 1 | 1 | 102265.1 | 2407.2 | 42.48x | 198000 | 12064 | 16.41x | Focused OME-TIFF region fast-path rerun. |
| Molecular-Devices-TIFF | 1 | 1 | 955.2 | 15.9 | 60.18x | 175808 | 9600 | 18.31x | Focused TIFF-region fast-path rerun using public JDCE TIFF payload. |
| ND2 | 2 | 2 | 9279.1 | 4596.8 | 2.02x | 1045252 | 784492 | 1.17x | - |
| NIfTI | 2 | 1 | 375.2 | 3.1 | 119.61x | 107852 | 12480 | 8.64x | One XML sidecar rejected by both. |
| OME-TIFF | 2 | 2 | 804.2 | 13.0 | 61.93x | 99860 | 11200 | 8.84x | Focused OME companion TIFF-region fast-path rerun. |
| OME-XML | 2 | 2 | 1026.7 | 2.4 | 425.37x | 155684 | 11200 | 13.26x | Sampled files are tiny inline BinData planes. |
| Olympus-FluoView | 1 | 1 | 4940.8 | 335.0 | 14.75x | 176368 | 36160 | 4.88x | Focused TIFF-region fast-path rerun. |
| Olympus-OIR | 2 | 2 | 4988.0 | 845.5 | 2.55x | 200940 | 46792 | 3.92x | Focused TIFF-region fast-path rerun; worst speedup is the companion OME-TIFF row. |
| PNG | 2 | 2 | 394.2 | 4.4 | 85.99x | 86436 | 11520 | 7.47x | Complete-plane decodes; APNG is routed separately. |
| PerkinElmer-Columbus | 1 | 1 | 40318.5 | 17335.4 | 2.33x | 1509724 | 34080 | 44.30x | XML-index benchmark with 3696 planes. |
| PerkinElmer-Operetta | 2 | 2 | 616.1 | 28.9 | 16.80x | 94724 | 17172 | 5.49x | - |
| SDT | 1 | 1 | 8751.9 | 465.3 | 18.81x | 670068 | 40336 | 16.61x | - |
| SPC-FIFO | 1 | 1 | 940.0 | 132.4 | 7.10x | 144976 | 43200 | 3.36x | - |
| SVS | 2 | 2 | 2088.2 | 276.0 | 5.45x | 211200 | 13196 | 16.01x | - |
| ScanR | 1 | 1 | 1229.9 | 503.9 | 2.44x | 188808 | 14720 | 12.83x | Focused smoke run in `bench/target/scanr-benchmark-smoke.md`; Java and Rust both read 357 planes. |
| TIFF | 2 | 2 | 5920.4 | 29.3 | 201.81x | 193596 | 9280 | 19.93x | Focused TIFF-region fast-path rerun. |
| Trestle | 2 | 2 | 1261.7 | 71.0 | 16.64x | 216484 | 11520 | 18.10x | - |
| Vectra-QPTIFF | 2 | 2 | 1047.8 | 63.0 | 15.73x | 177832 | 12000 | 14.78x | - |
| Zeiss-CZI | 2 | 2 | 37.6 | 5.0 | 7.49x | 240840 | 13876 | 17.29x | Focused post-JPEG-XR-decoder rerun on the two sampled Open Microscopy CZI files. |
| Zeiss-LSM | 1 | 1 | 519.2 | 34.4 | 15.11x | 116740 | 9920 | 11.77x | Focused TIFF-region fast-path rerun on `testdata/lsm/colocsample1b.lsm`. |
| gateway_tests | 2 | 2 | 697.8 | 17.2 | 40.48x | 196864 | 11840 | 8.00x | - |



## Java parity & known divergences

Readers are checked against the reference Java Bio-Formats
(`bioformats_package.jar`) by `tests/java_parity_test.rs` with
`parity/BfParityOracle.java`. The reader harness is opt-in:
`BIOFORMATS_RS_JAVA_PARITY=1 cargo test --test java_parity_test -- --nocapture`
(skipped otherwise, so a plain `cargo test` needs no JVM).

Default reader parity runs gate **core metadata** and **OME metadata**. Core
coverage includes dimensions, pixel type, bit depth, image count, dimension
order, RGB/interleaved/indexed/little-endian flags, `rgbChannelCount`, and
`resolutionCount`. OME coverage includes image name, physical sizes X/Y/Z, time
increment, channel count, channel name, `samplesPerPixel`, and
emission/excitation wavelengths. The oracle also compares OME object-graph
summary counts: instruments, objectives, detectors, light sources, filters,
dichroics, plane metadata entries, ROIs/shapes, plates, wells, well samples, and
structured annotation counts for annotation types represented by Rust.

Zeiss LSM now maps the source-backed CZ-LSMINFO channel colors/names,
scan-information instrument graph, timestamp/position plane metadata, and
rotation/illumination/phase modulo annotations. Single-file
DimensionM/DimensionP acquisitions are split into Java-style logical series
with per-series plane offsets, image names, timestamps, and positions. The
scan-information OME projection follows Java's acquired-before-non-acquired
subblock ordering so skipped instrument blocks do not shift channel detector or
filter references. Current rich metadata implementations and real-fixture limits are recorded in
[the active ledger](TOFIX.md) and [audit index](AUDITLIST2.md); older completed
LSM/MDB/ROI items are no longer repeated here as unfinished work.

Pixel parity is evidence by default and becomes a gate with
`BIOFORMATS_RS_JAVA_PARITY_STRICT=1`. Pixel sampling compares top-left 256x256
crops for up to 64 planes per series (per-file caps may reduce this for very
slow fixtures), whole planes only when Java reports the plane is small enough
(<= 4 MiB), and one centered off-origin crop from plane 0. Very large Rust plane
reads are skipped above the harness memory budget. Pixel results are classified
**bitwise** / **tolerant** (<=5 levels, JPEG IDCT rounding) / **Java-bug** /
**mismatch**.

Release/CI strict pixel coverage can run the explicit ignored gate:
`BIOFORMATS_RS_JAVA_PARITY=1 BIOFORMATS_RS_JAVA_PARITY_STRICT=1 cargo test --test java_parity_test java_parity_strict_pixel_gate -- --ignored --nocapture`.
Optional fixture hooks are `BIOFORMATS_RS_QT_EXTERNAL_CODEC_FIXTURE` for a local
QuickTime H.264/HEVC/ProRes/DV-style sample and `BIOFORMATS_RS_PICOQUANT_FIXTURE`
for local PTU/PQRes coverage; both skip when unset.

Standalone `OmeMetadata::to_ome_xml` exports metadata-only OME XML with each
image's own pixel description. TIFF writers supply `TiffData` for the first
image whose pixels they store; other images retain `MetadataOnly`.

Writer parity is separate: `tests/java_writer_parity_test.rs` synthesizes small
Rust outputs, asks Java to read them, and fails on unannotated metadata or pixel
divergence. It runs by default when the Java jar/toolchain are present, and can
be disabled with `BIOFORMATS_RS_JAVA_PARITY=0`.

Core and OME metadata are treated as hard parity gates. The remaining documented
known divergences are pixel-only:

- **JPEG-compressed pixels** (whole-slide SVS/SCN/NDPI, VSI overview, baseline
  JPEG). These match Java to within ±1–3 levels per sample but not bitwise: the
  pure-Rust JPEG decoder uses a different integer IDCT than libjpeg-turbo. Counted
  as *tolerant*, not failures.

- **BigDataViewer HDF5 (`bdv`), setup-8 levels.** Our decode is correct; Java
  diverges because the libhdf5 (1.10.5) bundled in Bio-Formats has an off-by-one
  in `H5Zscaleoffset.c` that mis-reads full-precision scale-offset chunks (fixed
  upstream only in HDF5 2.0.0). Classified **⚠ Java-bug**, not a failure. Full
  write-up in `bioformats_bug.txt`.


## How to cite

If you use this package, cite the original Bio-Formats paper:

```text
Melissa Linkert, Curtis T. Rueden, Chris Allan, Jean-Marie Burel, Will Moore,
Andrew Patterson, Brian Loranger, Josh Moore, Carlos Neves, Donald MacDonald,
Aleksandra Tarkowska, Caitlin Sticco, Emma Hill, Mike Rossner, Kevin W.
Eliceiri, and Jason R. Swedlow (2010) Metadata matters: access to image data
in the real world. The Journal of Cell Biology 189(5), 777-782.
doi: 10.1083/jcb.201004104
```

If you use our translation, we recommend that you also cite the precise version you use. If you link to [crates.io](http://crates.io), you can cite the version number;
but if you link to our Git repository, for reproducibility, it is better that you provide the URL to the repository and the git hash (Github lists it high up on the page as 7 letters, under Code button, e.g. '21751cd')

In addition, we appreciate if you cite the paper below describing the translation approach. If for some reason you struggle with journal citation limits, please prioritizing citing the original software over our translation paper.

> Johan Henriksson. Static analysis-guided agentic AI translation enables Rust as a full stack bioinformatics language. arXiv:2608.13029, 2026. https://doi.org/10.48550/arXiv.2608.13029


## License

GPL v2 or later (`GPL-2.0-or-later`) by default, matching the upstream Bio-Formats
`formats-gpl` grant ("either version 2 of the License, or (at your option) any
later version"). Bio-Formats' `formats-bsd`/`formats-api` components are BSD-2-Clause;
because this crate also translates GPL readers by default, the combined work is
GPL-2.0-or-later as distributed.

Readers are split the same way upstream splits them, under `src/formats/gpl/` and
`src/formats/bsd/` (mixed-format files gate their individual GPL readers with
`#[cfg(feature = "gpl")]`). The `gpl` cargo feature is on by default; disabling it
excludes all GPL-derived reader source from compilation, not just from the format
registry:

```bash
cargo build --no-default-features --features "jpegxr,tissuefaxs"
```

This produces a BSD-2-Clause-only binary, at the cost of most format coverage (the
majority of Bio-Formats readers are GPL upstream).
