//! Princeton Instruments SPE format reader.
//!
//! The SPE file has a 4100-byte binary header followed by raw pixel data.
//! Key header fields (offsets from SPEReader.java SpeHeaderEntry, all
//! little-endian): DATATYPE at 108 (short), WIDTH at 42 (short),
//! HEIGHT at 656 (short), NUM_FRAMES at 1446 (int), XML_OFFSET at 678 (long),
//! HEADER_VER at 1992 (float).
//!
//! SPE 3.0 can store frame metadata and a trailing XML footer. The XML
//! frame descriptor specifies count, pixel format and stride. Use the
//! binary header for older files or when a descriptor omits these fields.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::common::error::{BioFormatsError, Result};
use crate::common::metadata::{
    DimensionOrder, ImageMetadata, MetadataLevel, MetadataOptions, MetadataValue,
};
use crate::common::pixel_type::PixelType;
use crate::common::reader::FormatReader;
use crate::common::region::validate_region;

const HEADER_SIZE: u64 = 4100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeHeaderType {
    Float,
    Double,
    Long,
    Int,
    UnsignedInt,
    Short,
    Byte,
    String,
    DoubleArray,
    FloatArray,
    ShortArray,
    RoiArray,
}

#[derive(Clone, Copy)]
struct SpeHeaderEntry {
    name: &'static str,
    offset: usize,
    kind: SpeHeaderType,
}

const SPE_HEADER_ENTRIES: &[SpeHeaderEntry] = &[
    SpeHeaderEntry {
        name: "CONTROLLER_VER",
        offset: 0,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "LOGIC_OUTPUT",
        offset: 2,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "AMP_MODE",
        offset: 4,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "X_DIMENSION",
        offset: 6,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "MODE",
        offset: 8,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "EXPOSURE",
        offset: 10,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "VIRTUAL_XDIM",
        offset: 14,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "VIRTUAL_YDIM",
        offset: 16,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "Y_DIMENSION",
        offset: 18,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "DATE",
        offset: 20,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "VIRTUAL_CHIP",
        offset: 30,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "NOSCAN",
        offset: 34,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "DETECTOR_TEMP",
        offset: 36,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "DETECTOR_TYPE",
        offset: 40,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "WIDTH",
        offset: 42,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "TRIGGER_DIODE",
        offset: 44,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "DELAY_TIME",
        offset: 46,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "SHUTTER_CTRL",
        offset: 50,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ABSORB_LIVE",
        offset: 52,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ABSORB_MODE",
        offset: 54,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "CAN_VRTL_CHIP",
        offset: 56,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "THRESHOLD_MIN_LIVE",
        offset: 58,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "THRESHOLD_MIN_VAL",
        offset: 60,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "THRESHOLD_MAX_LIVE",
        offset: 64,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "THRESHOLD_MAX_VAL",
        offset: 66,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "AUTO_SPECTRO",
        offset: 70,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SPEC_CENTER_WAVELEN",
        offset: 72,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "SPEC_GLUE_FLAG",
        offset: 76,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SPEC_GLUE_START",
        offset: 78,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "SPEC_GLUE_END",
        offset: 82,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "SPEC_GLUE_MIN_OVRLP",
        offset: 86,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "SPEC_GLUE_FINAL_RES",
        offset: 90,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSAR_TYPE",
        offset: 94,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "CHIP_FLAG",
        offset: 96,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "X_PRE_PIXELS",
        offset: 98,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "X_POST_PIXELS",
        offset: 100,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "Y_PRE_PIXELS",
        offset: 102,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "Y_POST_PIXELS",
        offset: 104,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ASYNCH",
        offset: 106,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "DATATYPE",
        offset: 108,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PULSER_MODE",
        offset: 110,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PULSER_CHIP_ACCUMS",
        offset: 112,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PULSE_REP_EXP",
        offset: 114,
        kind: SpeHeaderType::UnsignedInt,
    },
    SpeHeaderEntry {
        name: "PULSE_REP_WIDTH",
        offset: 118,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSE_REP_DELAY",
        offset: 122,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSE_START_WIDTH",
        offset: 126,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSE_END_WIDTH",
        offset: 130,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSE_START_DELAY",
        offset: 134,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSE_END_DELAY",
        offset: 138,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "PULSE_INC_MODE",
        offset: 142,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PI_MAX_USED",
        offset: 144,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PI_MAX_MODE",
        offset: 146,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PI_MAX_GAIN",
        offset: 148,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "BCKGRND_SUB",
        offset: 150,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "PI_MAX_2NS_BRD",
        offset: 152,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "MIN_BLK",
        offset: 154,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "NUM_IN_BLK",
        offset: 156,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SPEC_MIRR_LOC",
        offset: 158,
        kind: SpeHeaderType::ShortArray,
    },
    SpeHeaderEntry {
        name: "SPEC_SLIT_LOC",
        offset: 162,
        kind: SpeHeaderType::ShortArray,
    },
    SpeHeaderEntry {
        name: "CUS_TIMING_FLAG",
        offset: 170,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "EXP_TIME_LOCAL",
        offset: 172,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "EXP_TIME_UTC",
        offset: 179,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "EXPOSURE_UNITS",
        offset: 186,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ADC_OFFSET",
        offset: 188,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ADC_RATE",
        offset: 190,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ADC_TYPE",
        offset: 192,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ADC_RESOLUTION",
        offset: 194,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ADC_BIT_ADJUST",
        offset: 196,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "GAIN",
        offset: 198,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "COMMENTS",
        offset: 200,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "GEOMETRIC",
        offset: 600,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "X_LABEL",
        offset: 602,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "CLEANS",
        offset: 618,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "LFLOAT",
        offset: 620,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SPEC_MIRROR_POS",
        offset: 622,
        kind: SpeHeaderType::ShortArray,
    },
    SpeHeaderEntry {
        name: "SPEC_SLIT_POS",
        offset: 626,
        kind: SpeHeaderType::FloatArray,
    },
    SpeHeaderEntry {
        name: "AUTO_CLEAN",
        offset: 642,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "CONT_CLEAN",
        offset: 644,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ABSORB_STRIP_NUM",
        offset: 646,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SPEC_SLIT_POS_UNITS",
        offset: 648,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SPEC_GROOVES",
        offset: 650,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "SOURCE_COMP",
        offset: 654,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "HEIGHT",
        offset: 656,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SCRAMBLE",
        offset: 658,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "LEXPOS",
        offset: 660,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "EXT_TRIGGER",
        offset: 662,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "LNOSCAN",
        offset: 664,
        kind: SpeHeaderType::Int,
    },
    SpeHeaderEntry {
        name: "ACCUMULATIONS",
        offset: 668,
        kind: SpeHeaderType::Int,
    },
    SpeHeaderEntry {
        name: "READOUT_TIME",
        offset: 672,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "TRIGGER_MODE",
        offset: 676,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "XML_OFFSET",
        offset: 678,
        kind: SpeHeaderType::Long,
    },
    SpeHeaderEntry {
        name: "VERSION",
        offset: 688,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "TYPE",
        offset: 704,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "FLAT_FIELD",
        offset: 706,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "KINETIC_TRIGGER",
        offset: 724,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "DATA_LABEL",
        offset: 726,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "SPARE4",
        offset: 742,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "PULSE_FILENAME",
        offset: 1178,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "ABSORB_FILENAME",
        offset: 1298,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "EXP_REPEATS",
        offset: 1418,
        kind: SpeHeaderType::UnsignedInt,
    },
    SpeHeaderEntry {
        name: "EXP_ACCUMS",
        offset: 1422,
        kind: SpeHeaderType::UnsignedInt,
    },
    SpeHeaderEntry {
        name: "YT_FLAG",
        offset: 1426,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "VERT_CLOCK_SPEED",
        offset: 1428,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "HW_ACCUM",
        offset: 1432,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "STORE_SYNC",
        offset: 1434,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "BLEMISH_APPLIED",
        offset: 1436,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "COSMIC_APPLIED",
        offset: 1438,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "COSMIC_TYPE",
        offset: 1440,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "COSMIC_THRESHOLD",
        offset: 1442,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "NUM_FRAMES",
        offset: 1446,
        kind: SpeHeaderType::Int,
    },
    SpeHeaderEntry {
        name: "MAX_INTENSITY",
        offset: 1450,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "MIN_INTENSITY",
        offset: 1454,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "Y_LABEL",
        offset: 1458,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "SHUTTER_TYPE",
        offset: 1474,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SHUTTER_COMP",
        offset: 1476,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "READOUT_MODE",
        offset: 1480,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "WINDOW_SIZE",
        offset: 1482,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "CLOCK_SPEED",
        offset: 1484,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "INTERFACE_TYPE",
        offset: 1486,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "NUM_EXP_ROIS",
        offset: 1488,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "CONTROLLER_NUM",
        offset: 1506,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "SOFTWARE",
        offset: 1508,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "NUM_ROIS",
        offset: 1510,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "ROI_BEGIN",
        offset: 1512,
        kind: SpeHeaderType::RoiArray,
    },
    SpeHeaderEntry {
        name: "FLAT_FIELD_FILE",
        offset: 1632,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "BACKGROUND_FILE",
        offset: 1752,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "BLEMISH_FILE",
        offset: 1872,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "HEADER_VER",
        offset: 1992,
        kind: SpeHeaderType::Float,
    },
    SpeHeaderEntry {
        name: "YT_INFO",
        offset: 1996,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "WINVIEW_ID",
        offset: 2996,
        kind: SpeHeaderType::Int,
    },
    // WinSpec/32 2.5 manual, Appendix C, pp. 242–243. Calibration
    // positions, values, coefficients and pulse parameters are IEEE
    // doubles. The XML offset at 678 remains an integer.
    SpeHeaderEntry {
        name: "X_SCALING_OFFSET",
        offset: 3000,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "X_SCALING_FACTOR",
        offset: 3008,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "X_SCALING_UNIT",
        offset: 3016,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_RESERVED",
        offset: 3017,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_SPECIAL_STRING",
        offset: 3018,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "X_RESERVED2",
        offset: 3058,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "X_CALIB_VALID",
        offset: 3098,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_INPUT_UNIT",
        offset: 3099,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_POLYNUM_UNIT",
        offset: 3100,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_POLYNUM_ORDER",
        offset: 3101,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_CALIB_COUNT",
        offset: 3102,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_PIXEL_POSITION",
        offset: 3103,
        kind: SpeHeaderType::DoubleArray,
    },
    SpeHeaderEntry {
        name: "X_CALIB_VALUE",
        offset: 3183,
        kind: SpeHeaderType::DoubleArray,
    },
    SpeHeaderEntry {
        name: "X_POLYNUM_COEFF",
        offset: 3263,
        kind: SpeHeaderType::DoubleArray,
    },
    SpeHeaderEntry {
        name: "X_LASER_POS",
        offset: 3311,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "X_RESERVED3",
        offset: 3319,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_CALIB_FLAG",
        offset: 3320,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "X_CALIB_LABEL",
        offset: 3321,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "X_EXPANSION",
        offset: 3402,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "Y_SCALING_OFFSET",
        offset: 3489,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "Y_SCALING_FACTOR",
        offset: 3497,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "Y_SCALING_UNIT",
        offset: 3505,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_RESERVED",
        offset: 3506,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_SPECIAL_STRING",
        offset: 3507,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "Y_RESERVED2",
        offset: 3547,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "Y_CALIB_VALID",
        offset: 3587,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_INPUT_UNIT",
        offset: 3588,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_POLYNUM_UNIT",
        offset: 3589,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_POLYNUM_ORDER",
        offset: 3590,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_CALIB_COUNT",
        offset: 3591,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_PIXEL_POSITION",
        offset: 3592,
        kind: SpeHeaderType::DoubleArray,
    },
    SpeHeaderEntry {
        name: "Y_CALIB_VALUE",
        offset: 3672,
        kind: SpeHeaderType::DoubleArray,
    },
    SpeHeaderEntry {
        name: "Y_POLYNUM_COEFF",
        offset: 3752,
        kind: SpeHeaderType::DoubleArray,
    },
    SpeHeaderEntry {
        name: "Y_LASER_POS",
        offset: 3800,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "Y_RESERVED3",
        offset: 3808,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_CALIB_FLAG",
        offset: 3809,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "Y_CALIB_LABEL",
        offset: 3810,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "Y_EXPANSION",
        offset: 3891,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "INTENSITY_STRING",
        offset: 3978,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "SPARE6",
        offset: 4018,
        kind: SpeHeaderType::String,
    },
    SpeHeaderEntry {
        name: "SPEC_TYPE",
        offset: 4043,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "SPEC_MODEL",
        offset: 4044,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "PULSE_BURST_USED",
        offset: 4045,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "PULSE_BURST_COUNT",
        offset: 4046,
        kind: SpeHeaderType::UnsignedInt,
    },
    SpeHeaderEntry {
        name: "PULSE_BURST_PERIOD",
        offset: 4050,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "PULSE_BRACKET_USED",
        offset: 4058,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "PULSE_BRACKET_TYPE",
        offset: 4059,
        kind: SpeHeaderType::Byte,
    },
    SpeHeaderEntry {
        name: "PULSE_TIMECONST_FAST",
        offset: 4060,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "PULSE_AMP_FAST",
        offset: 4068,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "PULSE_TIMECONST_SLOW",
        offset: 4076,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "PULSE_AMP_SLOW",
        offset: 4084,
        kind: SpeHeaderType::Double,
    },
    SpeHeaderEntry {
        name: "ANALOG_GAIN",
        offset: 4092,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "AV_GAIN_USED",
        offset: 4094,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "AV_GAIN",
        offset: 4096,
        kind: SpeHeaderType::Short,
    },
    SpeHeaderEntry {
        name: "LAST_VALUE",
        offset: 4098,
        kind: SpeHeaderType::Short,
    },
];

fn r_i16_le(b: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([b[off], b[off + 1]])
}
fn r_u16_le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn r_i32_le(b: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn r_f32_le(b: &[u8], off: usize) -> f32 {
    f32::from_bits(r_i32_le(b, off) as u32)
}
fn r_i64_le(b: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}
fn r_u8(b: &[u8], off: usize) -> u8 {
    b[off]
}

fn spe_string(hdr: &[u8], off: usize, len: usize) -> String {
    String::from_utf8_lossy(&hdr[off..off + len])
        .trim_matches(|c: char| c == '\0' || c.is_whitespace())
        .to_string()
}

// The WinSpec date occupies ten bytes including the terminator. Pair it
// with EXP_TIME_LOCAL only, since the UTC clock may fall on a different day.
fn spe_acquisition_date(date: &str, time: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if date.len() != 9
        || !date.is_ascii()
        || time.len() != 6
        || !time.as_bytes().iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let day = date[..2].parse::<u32>().ok()?;
    let month = MONTHS
        .iter()
        .position(|m| m.eq_ignore_ascii_case(&date[2..5]))?
        + 1;
    let year = date[5..].parse::<u32>().ok()?;
    let max_day = match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    let hour = time[..2].parse::<u32>().ok()?;
    let minute = time[2..4].parse::<u32>().ok()?;
    let second = time[4..].parse::<u32>().ok()?;
    if year == 0 || !(1..=max_day).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}"
    ))
}

fn spe_array_string<T: std::fmt::Display>(values: &[T]) -> String {
    let body = values
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{body}]")
}

fn spe_header_entry_len(index: usize) -> usize {
    SPE_HEADER_ENTRIES
        .get(index + 1)
        .map(|next| next.offset - SPE_HEADER_ENTRIES[index].offset)
        .unwrap_or(HEADER_SIZE as usize - SPE_HEADER_ENTRIES[index].offset)
}

fn populate_spe_header_metadata(hdr: &[u8], meta: &mut HashMap<String, MetadataValue>) {
    for (index, entry) in SPE_HEADER_ENTRIES.iter().enumerate() {
        if entry.kind == SpeHeaderType::RoiArray {
            continue;
        }
        let len = spe_header_entry_len(index);
        match entry.kind {
            SpeHeaderType::Float => {
                let value = r_f32_le(hdr, entry.offset);
                if value.is_normal() {
                    meta.insert(entry.name.into(), MetadataValue::Float(f64::from(value)));
                }
            }
            SpeHeaderType::Int | SpeHeaderType::UnsignedInt => {
                let bits = r_i32_le(hdr, entry.offset);
                let value = if entry.kind == SpeHeaderType::UnsignedInt {
                    i64::from(bits as u32)
                } else {
                    i64::from(bits)
                };
                if value > 0 {
                    meta.insert(entry.name.into(), MetadataValue::Int(value));
                }
            }
            SpeHeaderType::Short => {
                let value = r_u16_le(hdr, entry.offset);
                if value > 0 {
                    meta.insert(entry.name.into(), MetadataValue::Int(value as i64));
                }
            }
            SpeHeaderType::Double => {
                let value =
                    f64::from_le_bytes(hdr[entry.offset..entry.offset + 8].try_into().unwrap());
                if value.is_normal() {
                    meta.insert(entry.name.into(), MetadataValue::Float(value));
                }
            }
            SpeHeaderType::Long => {
                let value = r_i64_le(hdr, entry.offset);
                if value > 0 {
                    meta.insert(entry.name.into(), MetadataValue::Int(value));
                }
            }
            SpeHeaderType::Byte => {
                let value = r_u8(hdr, entry.offset);
                if value > 0 {
                    meta.insert(entry.name.into(), MetadataValue::Int(value as i64));
                }
            }
            SpeHeaderType::String => {
                let value = spe_string(hdr, entry.offset, len);
                if !value.is_empty() {
                    meta.insert(entry.name.into(), MetadataValue::String(value));
                }
            }
            SpeHeaderType::FloatArray => {
                let values: Vec<f32> = (0..len / 4)
                    .map(|i| r_f32_le(hdr, entry.offset + i * 4))
                    .collect();
                if values.iter().any(|v| v.is_normal()) {
                    meta.insert(
                        entry.name.into(),
                        MetadataValue::String(spe_array_string(&values)),
                    );
                }
            }
            SpeHeaderType::ShortArray => {
                let values: Vec<u16> = (0..len / 2)
                    .map(|i| r_u16_le(hdr, entry.offset + i * 2))
                    .collect();
                if values.iter().any(|v| *v > 0) {
                    meta.insert(
                        entry.name.into(),
                        MetadataValue::String(spe_array_string(&values)),
                    );
                }
            }
            SpeHeaderType::DoubleArray => {
                let values: Vec<f64> = hdr[entry.offset..entry.offset + len]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|chunk| f64::from_le_bytes(*chunk))
                    .collect();
                if values.iter().any(|v| v.is_normal()) {
                    meta.insert(
                        entry.name.into(),
                        MetadataValue::String(spe_array_string(&values)),
                    );
                }
            }
            SpeHeaderType::RoiArray => {}
        }
    }
}

fn spe_rois(hdr: &[u8]) -> Vec<SpeRoi> {
    let num_rois = r_u16_le(hdr, 1510) as usize;
    let max_rois = ((1632usize - 1512usize) / 12).min(num_rois);
    (0..max_rois)
        .map(|i| {
            let off = 1512 + i * 12;
            SpeRoi {
                start_x: r_u16_le(hdr, off),
                end_x: r_u16_le(hdr, off + 2),
                group_x: r_u16_le(hdr, off + 4),
                start_y: r_u16_le(hdr, off + 6),
                end_y: r_u16_le(hdr, off + 8),
                group_y: r_u16_le(hdr, off + 10),
            }
        })
        .collect()
}

#[derive(Clone, Copy)]
struct SpeRoi {
    start_x: u16,
    end_x: u16,
    group_x: u16,
    start_y: u16,
    end_y: u16,
    group_y: u16,
}

fn populate_spe_roi_metadata(hdr: &[u8], meta: &mut HashMap<String, MetadataValue>) {
    for (index, roi) in spe_rois(hdr).iter().enumerate() {
        let prefix = format!("ROI {}", index + 1);
        meta.insert(
            format!("{prefix} Start X"),
            MetadataValue::Int(roi.start_x as i64),
        );
        meta.insert(
            format!("{prefix} End X"),
            MetadataValue::Int(roi.end_x as i64),
        );
        meta.insert(
            format!("{prefix} Group X"),
            MetadataValue::Int(roi.group_x as i64),
        );
        meta.insert(
            format!("{prefix} Start Y"),
            MetadataValue::Int(roi.start_y as i64),
        );
        meta.insert(
            format!("{prefix} End Y"),
            MetadataValue::Int(roi.end_y as i64),
        );
        meta.insert(
            format!("{prefix} Group Y"),
            MetadataValue::Int(roi.group_y as i64),
        );
    }
}

/// SPE datatype codes
fn spe_pixel_type(datatype: i16) -> Result<(PixelType, u8)> {
    // Per SPEReader.java: FLOAT=0, INT32=1, INT16=2, UNINT16=3, UNINT32=4.
    Ok(match datatype {
        0 => (PixelType::Float32, 32),
        1 => (PixelType::Int32, 32),
        2 => (PixelType::Int16, 16),
        3 => (PixelType::Uint16, 16),
        // Preserve the Java code 4 and support the WinSpec UINT32 code 8.
        4 | 8 => (PixelType::Uint32, 32),
        _ => {
            return Err(BioFormatsError::Format(format!(
                "SPE: invalid pixel type {datatype}"
            )))
        }
    })
}

/// Replicate Java SPEReader.SpeHeader.getStackSize (904-919): used as a
/// fallback to derive the frame count when NUM_FRAMES < 1.
///
/// Offsets (all little-endian, matching SpeHeaderEntry):
///   HEIGHT     = 656 (short, Y dim of raw data / "stripe")
///   NOSCAN     =  34 (short, old num scans; usually -1, i.e. 65535 unsigned)
///   LNOSCAN    = 664 (int, number of scans for early WinX)
///   NUM_FRAMES =1446 (int)
///
/// Note: Java's getShort reads an UNSIGNED 16-bit value (no sign extension),
/// so the `noscan == 65535` check is performed against the unsigned reading
/// (r_u16_le), matching Java exactly.
fn spe_stack_size(hdr: &[u8]) -> i32 {
    let stripe = r_u16_le(hdr, 656) as i32; // HEIGHT
    let noscan = r_u16_le(hdr, 34) as i32; // NOSCAN
    let num_frames = r_i32_le(hdr, 1446); // NUM_FRAMES
    if stripe == 0 || noscan == 0 {
        return num_frames;
    }
    if noscan == 65535 {
        let lnoscan = r_i32_le(hdr, 664); // LNOSCAN
        if lnoscan == -1 || lnoscan == 0 {
            num_frames
        } else {
            lnoscan / stripe
        }
    } else {
        noscan / stripe
    }
}

// Some older writers store an XML footer without updating HEADER_VER.
// A reserved offset can also point at pixel bytes such as 0x413c ("<A").
// Inspect the whole opening tag without allocating the candidate footer.
fn has_xml_opening(file: &mut File, offset: u64) -> Result<bool> {
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    if reader.fill_buf()?.starts_with(b"\xef\xbb\xbf") {
        reader.consume(3);
    }
    let mut opening = false;
    let mut initial = false;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(false);
        }
        for &byte in buf {
            if !opening {
                if byte == 0 || byte.is_ascii_whitespace() {
                    continue;
                }
                if byte != b'<' {
                    return Ok(false);
                }
                opening = true;
            } else if !initial {
                if !byte.is_ascii_alphabetic() && !matches!(byte, b'?' | b'!' | b'_') {
                    return Ok(false);
                }
                initial = true;
            } else if byte == b'>' {
                return Ok(true);
            } else if byte == b'<' || (byte.is_ascii_control() && !byte.is_ascii_whitespace()) {
                return Ok(false);
            }
        }
        let n = buf.len();
        reader.consume(n);
    }
}

/// Read the SPE 3.0 trailing XML footer starting at `offset` to EOF.
fn read_xml_footer(f: &mut File, offset: u64) -> Result<String> {
    let len = f.metadata().map_err(BioFormatsError::Io)?.len();
    if offset >= len {
        return Ok(String::new());
    }
    f.seek(SeekFrom::Start(offset))
        .map_err(BioFormatsError::Io)?;
    let mut buf = Vec::with_capacity((len - offset) as usize);
    f.read_to_end(&mut buf).map_err(BioFormatsError::Io)?;
    let mut xml = String::from_utf8(buf)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    let padding = |c: char| c == '\0' || c.is_whitespace();
    xml.truncate(xml.trim_end_matches(padding).len());
    let start = xml.len() - xml.trim_start_matches(padding).len();
    xml.drain(..start);
    Ok(xml)
}

#[derive(Default)]
struct FrameLayout {
    size: Option<u64>,
    stride: Option<u64>,
    count: Option<u32>,
    pixel_type: Option<(PixelType, u8)>,
    region: Option<(u32, u32)>,
}

// Read only DataFormat. Acquisition history may contain stale copies
// of the settings and can be much larger than the frame description.
fn xml_frame_layout(xml: impl BufRead, legacy_datatype: i16) -> Result<FrameLayout> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buffer = Vec::new();
    let mut layout = FrameLayout::default();
    let mut in_frame = false;
    let mut regions = 0;
    // Some SPE3 cameras publish repeated or multiple equal-width regions
    // while leaving only the first region's dimensions in the legacy header.
    let mut packed_regions = Some((0u32, 0u32));
    let mut block_depth = 0usize;
    while let Ok(event) = reader.read_event_into(&mut buffer) {
        let empty = matches!(&event, Event::Empty(_));
        match event {
            Event::End(e) if e.local_name().as_ref() == b"DataFormat" => break,
            Event::End(e) if in_frame && e.local_name().as_ref() == b"DataBlock" => {
                if block_depth == 0 {
                    break;
                }
                block_depth -= 1;
            }
            Event::Start(e) if e.local_name().as_ref() == b"DataHistories" => break,
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == b"DataBlock" => {
                let mut frame = false;
                let mut region = false;
                let mut width = None;
                let mut height = None;
                let mut count = None;
                let mut stride = None;
                let mut size = None;
                let mut format = None;
                for attr in e.attributes().flatten() {
                    // XML character references and whitespace padding do
                    // not change a numeric frame or region attribute.
                    let decoded = attr
                        .decoded_and_normalized_value(
                            quick_xml::XmlVersion::Implicit1_0,
                            reader.decoder(),
                        )
                        .unwrap_or_default();
                    let value = decoded.trim();
                    match attr.key.as_ref() {
                        b"type" => {
                            frame = value == "Frame";
                            region = value == "Region";
                        }
                        b"width" => width = value.parse::<u32>().ok(),
                        b"height" => height = value.parse::<u32>().ok(),
                        b"count" => count = value.parse::<u32>().ok(),
                        b"stride" => stride = Some(value.parse::<u64>()),
                        b"size" => size = value.parse::<u64>().ok().filter(|n| *n > 0),
                        b"pixelFormat" => {
                            format = match value {
                                "MonochromeUnsigned16" => Some((PixelType::Uint16, 16)),
                                "MonochromeUnsigned32" => Some((PixelType::Uint32, 32)),
                                "MonochromeFloating32" => Some((PixelType::Float32, 32)),
                                "MonochromeSigned16" => Some((PixelType::Int16, 16)),
                                "MonochromeSigned32" => Some((PixelType::Int32, 32)),
                                _ => None,
                            }
                        }
                        _ => {}
                    }
                }
                if in_frame && !empty {
                    block_depth += 1;
                }
                if frame {
                    if in_frame {
                        break;
                    }
                    in_frame = true;
                    layout.stride = stride
                        .transpose()
                        .map_err(|_| BioFormatsError::Format("SPE: invalid frame stride".into()))?;
                    layout.count = count.filter(|&v| v > 0);
                    layout.size = size;
                    // Use the same fallback here as in set_id. Repeated
                    // regions need the sample size to verify packed strides.
                    layout.pixel_type = format.or_else(|| spe_pixel_type(legacy_datatype).ok());
                    if empty {
                        break;
                    }
                } else if in_frame && region && block_depth == usize::from(!empty) {
                    regions += 1;
                    let count = count.unwrap_or(1);
                    let dims = width.zip(height).filter(|&(w, h)| w > 0 && h > 0);
                    // A singleton does not need stride information.
                    layout.region = if regions == 1 && count == 1 {
                        dims
                    } else {
                        None
                    };
                    packed_regions = packed_regions.and_then(|(previous, total)| {
                        let (w, h) = dims?;
                        let bytes = layout.pixel_type?.0.bytes_per_sample() as u64;
                        let packed = (u64::from(w) * u64::from(h)).checked_mul(bytes)?;
                        let region_stride = match stride {
                            Some(n) => n.ok()?,
                            None => size?,
                        };
                        if count == 0 || (previous != 0 && previous != w) || region_stride != packed
                        {
                            return None;
                        }
                        Some((w, total.checked_add(h.checked_mul(count)?)?))
                    });
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    if layout.region.is_none() && regions > 0 {
        layout.region = packed_regions;
    }
    Ok(layout)
}

pub struct SpeReader {
    level: MetadataLevel,
    file: Option<File>,
    frame_stride: u64,
    pixel_end: u64,
    path: Option<PathBuf>,
    meta: Option<ImageMetadata>,
}

impl SpeReader {
    // Java returns blank pixels when the complete plane is unavailable.
    // Never treat the XML footer as part of a truncated frame. set_id
    // checks the last frame's end for overflow.
    fn frame_offset(&self, plane: u32) -> Result<Option<u64>> {
        let meta = self.meta.as_ref().ok_or(BioFormatsError::NotInitialized)?;
        if plane >= meta.image_count {
            return Err(BioFormatsError::PlaneOutOfRange(plane));
        }
        let offset = HEADER_SIZE + u64::from(plane) * self.frame_stride;
        let bytes = u64::from(meta.size_x)
            * u64::from(meta.size_y)
            * meta.pixel_type.bytes_per_sample() as u64;
        Ok((offset + bytes <= self.pixel_end).then_some(offset))
    }

    pub fn new() -> Self {
        SpeReader {
            level: MetadataLevel::All,
            file: None,
            frame_stride: 0,
            pixel_end: 0,
            path: None,
            meta: None,
        }
    }
}

impl Default for SpeReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FormatReader for SpeReader {
    fn is_this_type_by_name(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("spe"))
            .unwrap_or(false)
    }

    fn is_this_type_by_bytes(&self, header: &[u8]) -> bool {
        // Java SPEReader.isThisType only checks FormatTools.validStream(stream, 4, false).
        header.len() >= 4
    }

    fn suffix_necessary(&self) -> bool {
        // Java SPEReader keeps the FormatReader default suffixNecessary = true.
        true
    }

    fn set_metadata_options(&mut self, options: MetadataOptions) {
        self.level = options.level;
    }

    fn set_id(&mut self, path: &Path) -> Result<()> {
        self.close()?;
        let mut f = File::open(path).map_err(BioFormatsError::Io)?;
        let mut hdr = vec![0u8; HEADER_SIZE as usize];
        f.read_exact(&mut hdr).map_err(BioFormatsError::Io)?;

        // Offsets from SPEReader.java SpeHeaderEntry (all little-endian):
        //  DATATYPE   = 108 (short)
        //  WIDTH      =  42 (short)
        //  HEIGHT     = 656 (short)
        //  NUM_FRAMES =1446 (int)
        //  EXPOSURE   =  10 (float seconds)
        //  DATE       =  20 (10 bytes, byte string)
        //  XML_OFFSET = 678 (long)
        //  HEADER_VER =1992 (float)
        let datatype = r_i16_le(&hdr, 108);
        let header_ver = r_f32_le(&hdr, 1992);
        let xml_offset = r_i64_le(&hdr, 678);

        let count = r_i32_le(&hdr, 1446);
        let legacy_count = if count < 1 {
            spe_stack_size(&hdr)
        } else {
            count
        };
        let mut layout = FrameLayout::default();
        let mut pixel_end = f.metadata()?.len();
        // Pre-3 files can contain reserved bytes at 678. A footer cannot
        // start inside the fixed header or beyond the end of the file.
        let mut footer = u64::try_from(xml_offset)
            .ok()
            .filter(|offset| (HEADER_SIZE..pixel_end).contains(offset));

        // A pre-3 header can also have an in-range reserved value. Confirm
        // markup before treating the rest of the pixels as a footer. Some
        // writers leave an old version number despite providing valid XML.
        if let Some(offset) = footer.filter(|_| header_ver < 3.0 || header_ver.is_nan()) {
            // Even complete XML-like sequences can occur in real pixel
            // values. If an offset overlaps a complete legacy stack, only
            // let an actual SPE frame descriptor override that stack.
            let overlaps_pixels = spe_pixel_type(datatype)
                .ok()
                .and_then(|(ty, _)| {
                    let plane = u64::from(r_u16_le(&hdr, 42))
                        * u64::from(r_u16_le(&hdr, 656))
                        * ty.bytes_per_sample() as u64;
                    plane
                        .checked_mul(u64::try_from(legacy_count).ok()?)?
                        .checked_add(HEADER_SIZE)
                })
                .is_some_and(|end| offset < end && end <= pixel_end);
            if !has_xml_opening(&mut f, offset)? {
                footer = None;
            } else if overlaps_pixels {
                f.seek(SeekFrom::Start(offset))?;
                let probe = xml_frame_layout(BufReader::new(&mut f), datatype)?;
                if probe.pixel_type.is_none() {
                    footer = None;
                } else {
                    layout = probe;
                }
            }
        }

        let mut meta_map: HashMap<String, MetadataValue> = HashMap::new();
        if self.level != MetadataLevel::Minimal {
            populate_spe_header_metadata(&hdr, &mut meta_map);
            if self.level == MetadataLevel::All {
                populate_spe_roi_metadata(&hdr, &mut meta_map);
            }
            let has_footer = header_ver >= 3.0 || footer.is_some();
            meta_map.insert("metadataComplete".into(), MetadataValue::Bool(!has_footer));
            if has_footer {
                meta_map.insert("XML_OFFSET".into(), MetadataValue::Int(xml_offset));
            }
        }
        if let Some(offset) = footer {
            pixel_end = offset;
            // Minimal reads only need the frame descriptor. Avoid loading
            // the rest of the acquisition history into memory.
            if self.level == MetadataLevel::Minimal {
                if layout.pixel_type.is_none() {
                    f.seek(SeekFrom::Start(pixel_end))?;
                    layout = xml_frame_layout(BufReader::new(&mut f), datatype)?;
                }
            } else {
                let xml = read_xml_footer(&mut f, offset)?;
                if !xml.is_empty() {
                    // An overlapping legacy offset was already checked by
                    // parsing this descriptor before accepting the footer.
                    if layout.pixel_type.is_none() {
                        layout = xml_frame_layout(xml.as_bytes(), datatype)?;
                    }
                    meta_map.insert("XMLFooter".into(), MetadataValue::String(xml));
                }
            }
        }

        let (xdim, ydim) = match layout.region {
            Some(dims) => dims,
            None => (
                positive_u16_dim(r_u16_le(&hdr, 42), "width")?,
                positive_u16_dim(r_u16_le(&hdr, 656), "height")?,
            ),
        };
        let numframes = match layout.count {
            Some(count) => count,
            None => positive_i32_dim(legacy_count, "frame count")?,
        };
        let (pixel_type, bpp) = match layout.pixel_type {
            Some(format) => format,
            None => spe_pixel_type(datatype)?,
        };
        let plane_bytes = (u64::from(xdim) * u64::from(ydim))
            .checked_mul(pixel_type.bytes_per_sample() as u64)
            .ok_or_else(|| BioFormatsError::Format("SPE: frame size overflow".into()))?;
        let frame_size = layout.size.unwrap_or(plane_bytes);
        let frame_stride = layout.stride.unwrap_or(frame_size);
        if frame_size < plane_bytes || frame_stride < frame_size {
            return Err(BioFormatsError::Format(
                "SPE: frame stride smaller than image".into(),
            ));
        }
        frame_stride
            .checked_mul(u64::from(numframes - 1))
            .and_then(|n| n.checked_add(HEADER_SIZE))
            .and_then(|n| n.checked_add(plane_bytes))
            .ok_or_else(|| BioFormatsError::Format("SPE payload size overflows".into()))?;
        self.frame_stride = frame_stride;
        self.pixel_end = pixel_end;
        self.file = Some(f);
        self.meta = Some(ImageMetadata {
            size_x: xdim,
            size_y: ydim,
            // Java: sizeZ=1, sizeC=1, sizeT=numFrames, order "XYZTC".
            size_z: 1,
            size_c: 1,
            size_t: numframes,
            pixel_type,
            bits_per_pixel: (bpp).into(),
            image_count: numframes,
            dimension_order: DimensionOrder::XYZTC,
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
        self.path = Some(path.to_path_buf());
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        self.file = None;
        self.path = None;
        self.meta = None;
        Ok(())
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
        let offset = self.frame_offset(plane_index)?;
        let meta = self.metadata();
        validate_region("SPE", meta.size_x, meta.size_y, x, y, w, h)?;
        let bps = meta.pixel_type.bytes_per_sample() as u64;
        let stride = u64::from(meta.size_x) * bps;
        let len = usize::try_from(u64::from(w) * u64::from(h) * bps)
            .map_err(|_| BioFormatsError::Format("SPE region size overflow".into()))?;
        let mut out = Vec::new();
        out.try_reserve_exact(len)
            .map_err(|_| BioFormatsError::InvalidData("SPE: region too large".into()))?;
        out.resize(len, 0);
        if let Some(offset) = offset {
            let start = offset + u64::from(y) * stride + u64::from(x) * bps;
            crate::common::io::read_raw_rows(
                self.file.as_mut().ok_or(BioFormatsError::NotInitialized)?,
                start,
                stride,
                w as usize * bps as usize,
                &mut out,
            )?;
        }
        Ok(out)
    }

    fn open_thumb_bytes(&mut self, plane_index: u32) -> Result<Vec<u8>> {
        if self.frame_offset(plane_index)?.is_none() {
            // Avoid synthesizing and scaling a potentially huge blank frame.
            let meta = self.metadata();
            let (w, h) = crate::common::thumbnail::thumbnail_dimensions(meta);
            return Ok(vec![
                0;
                (w * h) as usize * meta.pixel_type.bytes_per_sample()
            ]);
        }
        crate::common::thumbnail::region_thumbnail(self, plane_index)
    }

    fn ome_metadata(&self) -> Option<crate::common::ome_metadata::OmeMetadata> {
        use crate::common::ome_metadata::{create_lsid, OmeMetadata, OmeROI, OmeShape};
        let meta = self.meta.as_ref()?;
        let mut ome = OmeMetadata::from_image_metadata(meta);
        // MetadataTools.populatePixels sets the image name to the file's basename.
        if let (Some(path), Some(img)) = (self.path.as_ref(), ome.images.get_mut(0)) {
            img.name = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string());
        }
        if self.level != MetadataLevel::Minimal {
            if let (Some(MetadataValue::String(date)), Some(MetadataValue::String(time))) = (
                meta.series_metadata.get("DATE"),
                meta.series_metadata.get("EXP_TIME_LOCAL"),
            ) {
                ome.images[0].acquisition_date = spe_acquisition_date(date, time);
            }
        }
        if self.level != MetadataLevel::All {
            return Some(ome);
        }
        let roi_count = spe_metadata_roi_count(meta);
        for index in 0..roi_count {
            let prefix = format!("ROI {}", index + 1);
            let start_x = spe_metadata_i64(meta, &format!("{prefix} Start X"))?;
            let end_x = spe_metadata_i64(meta, &format!("{prefix} End X"))?;
            let start_y = spe_metadata_i64(meta, &format!("{prefix} Start Y"))?;
            let end_y = spe_metadata_i64(meta, &format!("{prefix} End Y"))?;
            if end_x < start_x || end_y < start_y {
                continue;
            }
            let group_x = spe_metadata_i64(meta, &format!("{prefix} Group X"))?;
            let group_y = spe_metadata_i64(meta, &format!("{prefix} Group Y"))?;
            let id = create_lsid("ROI", &[index]);
            ome.images[0].roi_refs.push(id.clone());
            ome.rois.push(OmeROI {
                id: Some(id),
                name: Some(prefix.clone()),
                shapes: vec![
                    OmeShape::Label {
                        text: Some(format!(
                            "{prefix}, X-Binning = {group_x}, Y-Binning = {group_y}"
                        )),
                        font_size: None,
                        stroke_width: None,
                        x: start_x as f64,
                        y: start_y as f64,
                        the_z: None,
                        the_t: None,
                        the_c: None,
                    },
                    OmeShape::Rectangle {
                        x: start_x as f64,
                        y: start_y as f64,
                        width: (end_x - start_x + 1) as f64,
                        height: (end_y - start_y + 1) as f64,
                        the_z: None,
                        the_t: None,
                        the_c: None,
                    },
                ],
            });
        }
        Some(ome)
    }
}

fn spe_metadata_i64(meta: &ImageMetadata, key: &str) -> Option<i64> {
    match meta.series_metadata.get(key) {
        Some(MetadataValue::Int(value)) => Some(*value),
        _ => None,
    }
}

fn spe_metadata_roi_count(meta: &ImageMetadata) -> usize {
    let mut count = 0usize;
    while meta
        .series_metadata
        .contains_key(&format!("ROI {} Start X", count + 1))
    {
        count += 1;
    }
    count
}

fn positive_u16_dim(value: u16, label: &str) -> Result<u32> {
    if value == 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "SPE header has non-positive {label}"
        )));
    }
    Ok(value as u32)
}

fn positive_i32_dim(value: i32, label: &str) -> Result<u32> {
    if value <= 0 {
        return Err(BioFormatsError::UnsupportedFormat(format!(
            "SPE header has non-positive {label}"
        )));
    }
    Ok(value as u32)
}

#[cfg(test)]
mod tests {
    use super::SpeReader;
    use crate::common::metadata::MetadataValue;
    use crate::common::ome_metadata::OmeShape;
    use crate::common::reader::FormatReader;

    #[test]
    fn spe_frame_metadata_and_footer_are_excluded_from_pixels() {
        let path = std::env::temp_dir().join(format!("spe_stride_{}.spe", std::process::id()));
        let mut bytes = vec![0u8; 4100];
        bytes[42..44].copy_from_slice(&2u16.to_le_bytes());
        bytes[656..658].copy_from_slice(&2u16.to_le_bytes());
        bytes[108..110].copy_from_slice(&3i16.to_le_bytes());
        bytes[1446..1450].copy_from_slice(&3i32.to_le_bytes());
        bytes.extend_from_slice(&[1, 0, 2, 0, 3, 0, 4, 0, 255, 255, 255, 255]);
        bytes.extend_from_slice(&[5, 0, 6, 0, 7, 0, 8, 0, 255, 255, 255, 255]);
        bytes.extend_from_slice(&[9, 0]);
        let offset = bytes.len() as i64;
        bytes[678..686].copy_from_slice(&offset.to_le_bytes());
        bytes.extend_from_slice(br#"<DataFormat><DataBlock stride="12" type="Frame" size="8"><DataBlock type="Region" stride="8"/></DataBlock></DataFormat>"#);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
            [6, 0, 8, 0]
        );
        assert_eq!(reader.open_bytes(1).unwrap(), [5, 0, 6, 0, 7, 0, 8, 0]);
        assert_eq!(reader.open_bytes_region(2, 0, 0, 1, 1).unwrap(), [0, 0]);
        assert_eq!(
            reader.open_thumb_bytes(1).unwrap(),
            [5, 0, 6, 0, 7, 0, 8, 0]
        );
        assert_eq!(reader.open_thumb_bytes(2).unwrap(), [0; 8]);
        assert!(reader.open_thumb_bytes(3).is_err());
        reader.set_metadata_options(super::MetadataOptions {
            level: super::MetadataLevel::Minimal,
            ..Default::default()
        });
        reader.set_id(&path).unwrap();
        assert!(reader.metadata().series_metadata.is_empty());
        assert_eq!(
            reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
            [6, 0, 8, 0]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spe_incomplete_large_float_frame_scales_only_the_blank_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blank.spe");
        let mut bytes = vec![0u8; 4100];
        bytes[42..44].copy_from_slice(&64000u16.to_le_bytes());
        bytes[656..658].copy_from_slice(&32000u16.to_le_bytes());
        bytes[1446..1450].copy_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(&1f32.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_thumb_bytes(0).unwrap(), vec![0; 128 * 64 * 4]);
    }

    #[test]
    fn spe_standalone_frame_keeps_stride_and_avoids_single_roi_dimensions() {
        let xml=br#"<DataBlock type="Frame" stride="32"><DataBlock type="Region" width="2" height="3"/><DataBlock type="Region" width="2" height="4"/></DataBlock>"#;
        let layout = super::xml_frame_layout(&xml[..], 3).unwrap();
        assert_eq!(layout.stride, Some(32));
        assert_eq!(layout.region, None);
    }

    #[test]
    fn spe3_frame_attributes_use_xml_values() {
        let xml = br#"<DataBlock type="Fr&#97;me" pixelFormat="MonochromeUnsigned&#49;6" count=" 2 " stride="&#x36;">
          <DataBlock type="Region" width="&#50;" height=" 1 "/>
        </DataBlock>"#;
        let layout = super::xml_frame_layout(&xml[..], 0).unwrap();
        assert_eq!(layout.pixel_type, Some((super::PixelType::Uint16, 16)));
        assert_eq!(layout.count, Some(2));
        assert_eq!(layout.stride, Some(6));
        assert_eq!(layout.region, Some((2, 1)));
    }

    #[test]
    fn spe3_uses_frame_layout_when_legacy_fields_are_stale() {
        let path = std::env::temp_dir().join(format!("spe3_layout_{}.spe", std::process::id()));
        let mut data = vec![0u8; 4100];
        data[42] = 1;
        data[656] = 2;
        data[1446] = 1;
        data[1992..1996].copy_from_slice(&3f32.to_le_bytes());
        data.extend([1, 0, 2, 0, 99, 99, 3, 0, 4, 0, 99, 99]);
        let offset = data.len() as i64;
        data[678..686].copy_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(br#"<SpeFormat><DataFormat><DataBlock type="Frame" count="2" stride="6" pixelFormat="MonochromeUnsigned16"><DataBlock type="Region" count="1" width="2" height="1" stride="4"/></DataBlock></DataFormat></SpeFormat>"#);
        std::fs::write(&path, data).unwrap();
        let mut reader = SpeReader::new();
        for level in [super::MetadataLevel::Minimal, super::MetadataLevel::All] {
            reader.set_metadata_options(super::MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(&path).unwrap();
            let m = reader.metadata();
            assert_eq!((m.size_x, m.size_y, m.size_t), (2, 1, 2));
            assert_eq!(m.pixel_type, super::PixelType::Uint16);
            assert_eq!(reader.open_bytes_region(1, 1, 0, 1, 1).unwrap(), [4, 0]);
        }
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spe3_contiguous_regions_override_stale_sensor_dimensions() {
        let path = std::env::temp_dir().join(format!("spe3_regions_{}.spe", std::process::id()));
        let mut data = vec![0u8; 4100];
        data[42] = 2;
        data[656] = 1;
        data[1446] = 1;
        data.extend(0u8..28);
        let offset = data.len() as i64;
        data[678..686].copy_from_slice(&offset.to_le_bytes());
        data.extend_from_slice(br#"<DataFormat><DataBlock type="Frame" pixelFormat="MonochromeUnsigned16" count="2" stride="14">
            <DataBlock type="Region" width="2" height="1" stride="4" count="2"/>
            <DataBlock type="Region" width="2" height="1" stride="4" count="1"></DataBlock>
            </DataBlock></DataFormat>"#);
        std::fs::write(&path, data).unwrap();
        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(
            (
                reader.metadata().size_x,
                reader.metadata().size_y,
                reader.metadata().size_t
            ),
            (2, 3, 2)
        );
        assert_eq!(
            reader.open_bytes_region(1, 1, 1, 1, 2).unwrap(),
            [20, 21, 24, 25]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spe3_repeated_regions_keep_legacy_datatype_and_explicit_frame_size() {
        let path = std::env::temp_dir().join(format!("spe3_repeated_{}.spe", std::process::id()));
        let mut bytes = vec![0u8; 4100];
        bytes[42] = 2;
        bytes[656] = 1;
        bytes[108] = 3;
        bytes[1446] = 2;
        bytes.extend([
            1, 0, 2, 0, 3, 0, 4, 0, 255, 255, 5, 0, 6, 0, 7, 0, 8, 0, 255, 255,
        ]);
        let xml_offset = bytes.len() as i64;
        bytes[678..686].copy_from_slice(&xml_offset.to_le_bytes());
        bytes.extend_from_slice(br#"<DataFormat><DataBlock type="Frame" size="10" count="2"><DataBlock type="Region" width="2" height="1" stride="4" count="2"/></DataBlock></DataFormat>"#);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SpeReader::new();
        for level in [super::MetadataLevel::Minimal, super::MetadataLevel::All] {
            reader.set_metadata_options(super::MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(&path).unwrap();
            assert_eq!(reader.metadata().size_y, 2);
            assert_eq!(
                reader.open_bytes_region(1, 1, 0, 1, 2).unwrap(),
                [6, 0, 8, 0]
            );
        }
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spe3_regions_outside_frame_do_not_supply_dimensions() {
        let xml=br#"<DataFormat><DataBlock type="Frame" stride="20"/><DataBlock type="Region" width="1" height="1"/></DataFormat>"#;
        let layout = super::xml_frame_layout(&xml[..], 3).unwrap();
        assert_eq!(layout.stride, Some(20));
        assert_eq!(layout.region, None);
    }

    #[test]
    fn spe2_reserved_bytes_cannot_turn_the_header_into_an_xml_footer() {
        let path = std::env::temp_dir().join(format!("spe2_reserved_{}.spe", std::process::id()));
        let mut bytes = vec![0u8; 4100];
        bytes[42] = 1;
        bytes[656] = 1;
        bytes[108] = 3;
        bytes[1446] = 1;
        bytes[1992..1996].copy_from_slice(&2.5f32.to_le_bytes());
        bytes[678] = 64;
        bytes.extend([42, 0]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [42, 0]);
        let metadata = &reader.metadata().series_metadata;
        assert!(!metadata.contains_key("XMLFooter"));
        assert!(matches!(
            metadata.get("metadataComplete"),
            Some(MetadataValue::Bool(true))
        ));
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spe2_reserved_offset_inside_pixels_keeps_complete_frame() {
        let path = std::env::temp_dir().join(format!("spe2_payload_{}.spe", std::process::id()));
        let mut bytes = vec![0u8; 4100];
        bytes[42] = 2;
        bytes[656] = 1;
        bytes[108] = 3;
        bytes[1446] = 1;
        bytes[1992..1996].copy_from_slice(&2.5f32.to_le_bytes());
        bytes[678..686].copy_from_slice(&4102i64.to_le_bytes());
        bytes.extend([42, 0, 60, 0]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SpeReader::new();
        for level in [super::MetadataLevel::Minimal, super::MetadataLevel::All] {
            reader.set_metadata_options(super::MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(0).unwrap(), [42, 0, 60, 0]);
            assert!(!reader.metadata().series_metadata.contains_key("XMLFooter"));
        }
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spe2_reserved_offset_with_xml_like_samples_keeps_complete_stack() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![0; 4100];
        bytes[42] = 2;
        bytes[656] = 1;
        bytes[108] = 3;
        bytes[1446] = 2;
        bytes[1992..1996].copy_from_slice(&2.5f32.to_le_bytes());
        bytes[678..686].copy_from_slice(&4104i64.to_le_bytes());
        bytes.extend(b"abcd<A/>");
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = SpeReader::new();
        for level in [super::MetadataLevel::Minimal, super::MetadataLevel::All] {
            reader.set_metadata_options(super::MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(file.path()).unwrap();
            assert_eq!(reader.open_bytes(1).unwrap(), b"<A/>");
            assert!(!reader.metadata().series_metadata.contains_key("XMLFooter"));
        }
    }

    #[test]
    fn spe2_reserved_offset_requires_a_complete_opening_tag() {
        let path = std::env::temp_dir().join(format!("spe2_xml_probe_{}.spe", std::process::id()));
        let mut data = vec![0u8; 4100];
        data[42] = 2;
        data[656] = 1;
        data[108] = 3;
        data[1446] = 1;
        data[1992..1996].copy_from_slice(&2.5f32.to_le_bytes());
        data[678..686].copy_from_slice(&4102i64.to_le_bytes());
        data.extend([42, 0, 60, 65]);
        std::fs::write(&path, &data).unwrap();
        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.open_bytes(0).unwrap(), [42, 0, 60, 65]);
        assert!(!reader.metadata().series_metadata.contains_key("XMLFooter"));
        reader.close().unwrap();
        data[678..686].copy_from_slice(&4104i64.to_le_bytes());
        data.extend(std::iter::repeat_n(b' ', 8191));
        data.extend_from_slice(br#"<DataFormat><DataBlock type="Frame" count="2" stride="2"><DataBlock type="Region" width="1" height="1"/></DataBlock></DataFormat>"#);
        std::fs::write(&path, data).unwrap();
        for level in [super::MetadataLevel::Minimal, super::MetadataLevel::All] {
            reader.set_metadata_options(super::MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(&path).unwrap();
            assert_eq!(reader.open_bytes(1).unwrap(), [60, 65]);
        }
        reader.close().unwrap();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn spe_reads_winspec_unsigned32() {
        let path = std::env::temp_dir().join(format!("spe_uint32_{}.spe", std::process::id()));
        let mut bytes = vec![0; 4100];
        bytes[42] = 2;
        bytes[656] = 1;
        bytes[108] = 8;
        bytes[1446] = 1;
        bytes.extend_from_slice(&[0, 0, 0, 0, 1, 2, 3, 255]);
        std::fs::write(&path, bytes).unwrap();
        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        assert_eq!(reader.metadata().pixel_type, super::PixelType::Uint32);
        assert_eq!(
            reader.open_bytes_region(0, 1, 0, 1, 1).unwrap(),
            [1, 2, 3, 255]
        );
        reader.close().unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn spe_byte_identification_matches_java_valid_stream_check() {
        let reader = SpeReader::new();
        assert!(!reader.is_this_type_by_bytes(&[0, 1, 2]));
        assert!(reader.is_this_type_by_bytes(&[0, 1, 2, 3]));
        assert!(reader.is_this_type_by_bytes(b"not actually spe"));
    }

    #[test]
    fn spe_date_uses_complete_winspec_field_and_local_time() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut bytes = vec![0; 4100];
        bytes[42] = 1;
        bytes[656] = 1;
        bytes[108] = 3;
        bytes[1446] = 1;
        // Exact date and local clock bytes from testdata/spe/test_000_.spe.
        bytes[20..30].copy_from_slice(b"02Jul2018\0");
        bytes[172..179].copy_from_slice(b"094615 ");
        bytes[179..186].copy_from_slice(b"234615 ");
        bytes.extend([42, 0]);
        std::fs::write(file.path(), bytes).unwrap();
        let mut reader = SpeReader::new();
        for level in [
            super::MetadataLevel::All,
            super::MetadataLevel::NoOverlays,
            super::MetadataLevel::Minimal,
        ] {
            reader.set_metadata_options(super::MetadataOptions {
                level,
                ..Default::default()
            });
            reader.set_id(file.path()).unwrap();
            let ome = reader.ome_metadata().unwrap();
            if level == super::MetadataLevel::Minimal {
                assert!(ome.images[0].acquisition_date.is_none());
            } else {
                assert!(
                    matches!(reader.metadata().series_metadata.get("DATE"), Some(MetadataValue::String(date)) if date == "02Jul2018")
                );
                assert_eq!(
                    ome.images[0].acquisition_date.as_deref(),
                    Some("2018-07-02T09:46:15")
                );
            }
            assert_eq!(reader.open_bytes(0).unwrap(), [42, 0]);
        }
        assert_eq!(
            super::spe_acquisition_date("29FEB2000", "235959").as_deref(),
            Some("2000-02-29T23:59:59")
        );
        assert!(super::spe_acquisition_date("29Feb1900", "235959").is_none());
        assert!(super::spe_acquisition_date("02Jul2018", "240000").is_none());
        assert!(super::spe_acquisition_date("02Jul2018", "").is_none());
    }

    #[test]
    fn spe_spectrometer_and_acquisition_fields_use_native_types() {
        let mut hdr = [0; 4100];
        let fields = [
            (72, "SPEC_CENTER_WAVELEN"),
            (78, "SPEC_GLUE_START"),
            (82, "SPEC_GLUE_END"),
            (86, "SPEC_GLUE_MIN_OVRLP"),
            (90, "SPEC_GLUE_FINAL_RES"),
            (118, "PULSE_REP_WIDTH"),
            (122, "PULSE_REP_DELAY"),
            (126, "PULSE_START_WIDTH"),
            (130, "PULSE_END_WIDTH"),
            (134, "PULSE_START_DELAY"),
            (138, "PULSE_END_DELAY"),
            (650, "SPEC_GROOVES"),
            (1442, "COSMIC_THRESHOLD"),
            (1450, "MAX_INTENSITY"),
            (1454, "MIN_INTENSITY"),
            (1476, "SHUTTER_COMP"),
        ];
        for (off, _) in fields {
            hdr[off..off + 4].copy_from_slice(&(off as f32 + 0.25).to_le_bytes());
        }
        hdr[1454..1458].copy_from_slice(&(-0.25f32).to_le_bytes());
        hdr[626..630].copy_from_slice(&1.5f32.to_le_bytes());
        hdr[638..642].copy_from_slice(&(-0.5f32).to_le_bytes());
        for off in [114, 1418, 1422, 4046] {
            hdr[off..off + 4].copy_from_slice(&0x80000001u32.to_le_bytes());
        }
        let mut meta = std::collections::HashMap::new();
        super::populate_spe_header_metadata(&hdr, &mut meta);
        for (off, key) in fields {
            let expected = if off == 1454 {
                -0.25
            } else {
                off as f64 + 0.25
            };
            assert!(
                matches!(meta[key], MetadataValue::Float(v) if v == expected),
                "{key}"
            );
        }
        assert_eq!(meta["SPEC_SLIT_POS"].to_string(), "[1.5, 0, 0, -0.5]");
        for key in [
            "PULSE_REP_EXP",
            "EXP_REPEATS",
            "EXP_ACCUMS",
            "PULSE_BURST_COUNT",
        ] {
            assert!(matches!(meta[key], MetadataValue::Int(2147483649)), "{key}");
        }
    }

    #[test]
    fn spe_calibration_and_pulse_fields_preserve_signed_fractions() {
        let mut hdr = [0; 4100];
        let mut put = |offset: usize, value: f64| {
            hdr[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        };
        for axis in [3000, 3489] {
            put(axis, -0.75);
            put(axis + 8, 1.125);
            put(axis + 103 + 9 * 8, 10.25);
            put(axis + 183, -37.5);
            put(axis + 263 + 5 * 8, -0.125);
            put(axis + 311, 513.5);
        }
        put(4050, 2.5);
        put(4084, -0.25);
        hdr[3320] = 200;
        hdr[3809] = 200;
        let mut meta = std::collections::HashMap::new();
        super::populate_spe_header_metadata(&hdr, &mut meta);
        for axis in ["X", "Y"] {
            let field = |key| meta[&format!("{axis}_{key}")].to_string();
            assert_eq!(field("SCALING_OFFSET"), "-0.75");
            assert_eq!(field("SCALING_FACTOR"), "1.125");
            assert_eq!(
                field("PIXEL_POSITION"),
                "[0, 0, 0, 0, 0, 0, 0, 0, 0, 10.25]"
            );
            assert_eq!(field("CALIB_VALUE"), "[-37.5, 0, 0, 0, 0, 0, 0, 0, 0, 0]");
            assert_eq!(field("POLYNUM_COEFF"), "[0, 0, 0, 0, 0, -0.125]");
            assert_eq!(field("LASER_POS"), "513.5");
            assert!(!meta.contains_key(&format!("{axis}_RESERVED3")));
        }
        assert!(matches!(
            meta["PULSE_BURST_PERIOD"],
            MetadataValue::Float(2.5)
        ));
        assert!(matches!(
            meta["PULSE_AMP_SLOW"],
            MetadataValue::Float(-0.25)
        ));
    }

    #[test]
    fn spe_projects_java_header_metadata_and_roi_rectangles() {
        let path = std::env::temp_dir().join("bioformats_spe_header_roi.spe");
        let mut bytes = vec![0u8; 4100];
        bytes[42..44].copy_from_slice(&10u16.to_le_bytes());
        bytes[656..658].copy_from_slice(&8u16.to_le_bytes());
        bytes[108..110].copy_from_slice(&3i16.to_le_bytes());
        bytes[1446..1450].copy_from_slice(&1i32.to_le_bytes());
        bytes[10..14].copy_from_slice(&0.125f32.to_le_bytes());
        bytes[36..40].copy_from_slice(&(-65.5f32).to_le_bytes());
        bytes[1992..1996].copy_from_slice(&2.5f32.to_le_bytes());
        bytes[158..160].copy_from_slice(&4u16.to_le_bytes());
        bytes[160..162].copy_from_slice(&5u16.to_le_bytes());
        bytes[172..179].copy_from_slice(b"12:3456");
        bytes[1510..1512].copy_from_slice(&1u16.to_le_bytes());
        bytes[1512..1514].copy_from_slice(&2u16.to_le_bytes());
        bytes[1514..1516].copy_from_slice(&7u16.to_le_bytes());
        bytes[1516..1518].copy_from_slice(&2u16.to_le_bytes());
        bytes[1518..1520].copy_from_slice(&3u16.to_le_bytes());
        bytes[1520..1522].copy_from_slice(&6u16.to_le_bytes());
        bytes[1522..1524].copy_from_slice(&3u16.to_le_bytes());
        bytes.extend(std::iter::repeat_n(0, 10 * 8));
        std::fs::write(&path, bytes).unwrap();

        let mut reader = SpeReader::new();
        reader.set_id(&path).unwrap();
        let metadata = &reader.metadata().series_metadata;
        assert!(matches!(
            metadata.get("EXPOSURE"),
            Some(MetadataValue::Float(0.125))
        ));
        assert!(matches!(
            metadata.get("DETECTOR_TEMP"),
            Some(MetadataValue::Float(-65.5))
        ));
        assert!(matches!(
            metadata.get("HEADER_VER"),
            Some(MetadataValue::Float(2.5))
        ));
        assert!(matches!(
            metadata.get("metadataComplete"),
            Some(MetadataValue::Bool(true))
        ));
        assert!(matches!(
            metadata.get("SPEC_MIRR_LOC"),
            Some(MetadataValue::String(value)) if value == "[4, 5]"
        ));
        assert!(matches!(
            metadata.get("EXP_TIME_LOCAL"),
            Some(MetadataValue::String(value)) if value == "12:3456"
        ));
        assert!(matches!(
            metadata.get("ROI 1 Start X"),
            Some(MetadataValue::Int(2))
        ));
        assert!(matches!(
            metadata.get("ROI 1 End Y"),
            Some(MetadataValue::Int(6))
        ));
        assert!(matches!(
            metadata.get("ROI 1 Group Y"),
            Some(MetadataValue::Int(3))
        ));

        let ome = reader.ome_metadata().unwrap();
        assert_eq!(ome.rois.len(), 1);
        assert_eq!(ome.images[0].roi_refs, ["ROI:0"]);
        assert_eq!(ome.rois[0].id.as_deref(), Some("ROI:0"));
        assert_eq!(ome.rois[0].name.as_deref(), Some("ROI 1"));
        assert!(matches!(
            ome.rois[0].shapes.as_slice(),
            [OmeShape::Label {
                x: 2.0, y: 3.0, text: Some(label), ..
            }, OmeShape::Rectangle {
                x: 2.0,
                y: 3.0,
                width: 6.0,
                height: 4.0,
                ..
            }] if label == "ROI 1, X-Binning = 2, Y-Binning = 3"
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn registry_does_not_route_non_spe_suffix_to_spe_byte_probe() {
        // Java SPEReader.isThisType(stream) accepts any 4-byte stream, but the
        // default suffixNecessary = true means only `.spe` paths reach it.
        assert!(SpeReader::new().suffix_necessary());
        let path = std::env::temp_dir().join(format!(
            "bioformats_spe_not_{}_garbage.bin",
            std::process::id()
        ));
        let mut x: u32 = 0x1234_5678;
        let bytes: Vec<u8> = (0..8192)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        std::fs::write(&path, &bytes).unwrap();
        assert!(crate::registry::ImageReader::open(&path).is_err());
        let _ = std::fs::remove_file(path);
    }
}
