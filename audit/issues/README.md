# Bio-Formats 9.0.0 issue drafts

For one GitHub issue, use the [combined report](combined.md) and attach [bioformats-9-repros.zip](bioformats-9-repros.zip).

Each link below opens a separate GitHub-ready report. The first heading is the title. All examples were run against the Java 9.0.0 release jar (build 8683f316), independently of the Rust translation. The small attachments use synthetic data only. No issues have been filed.

| Report | Attachment |
|---|---|
| [MRC RGB rows disagree with a full-plane read](mrc-rgb.md) | [reader-repros.zip](reader-repros.zip) |
| [MicroCT VFF crops use the wrong vertical origin](vff.md) | [reader-repros.zip](reader-repros.zip) |
| [Zeiss XRM crops ignore Y](xrm.md) | [reader-repros.zip](reader-repros.zip) |
| [JPEG 2000 reduced rows drift on odd widths](jpeg2000.md) | [reader-repros.zip](reader-repros.zip) |
| [SlideBook 7 allocates a short buffer for uint32 data](slidebook7-dtype.md) | [slidebook7-repros.zip](slidebook7-repros.zip) |
| [SlideBook 7 loses sparse double-digit channels](slidebook7-channels.md) | [slidebook7-repros.zip](slidebook7-repros.zip) |
| [CellSens ETS shifts tiles when the origin is positive](cellsens-origin.md) | [VerifyCellSens.java](VerifyCellSens.java) |
| [DICOM packed one-bit samples](dicom-bits.md) | [dicom-bits.zip](dicom-bits.zip) |
| [MRC complex and unsupported mode interpretation](mrc-types.md) | [reader-repros.zip](reader-repros.zip) |

The archives include their Java source. The CellSens case sets up a synthetic pyramid in memory using reflection and exercises the original reader's region assembly. It isolates the coordinate calculation and does not test parsing an Olympus file.

The Rust DICOM writer and standalone JPEG 2000 origin bugs were verified locally. They are excluded from these reports because those observations alone do not establish Java bugs.
