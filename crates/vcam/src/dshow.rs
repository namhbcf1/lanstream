#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{copy_nonoverlapping, null_mut};

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GUID {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

pub const S_OK: i32 = 0;
pub const S_FALSE: i32 = 1;
pub const E_NOTIMPL: i32 = -2147467263; // 0x80004001
pub const E_NOINTERFACE: i32 = -2147467262; // 0x80004002
pub const E_POINTER: i32 = -2147467261; // 0x80004003
pub const E_FAIL: i32 = -2147467259; // 0x80004005
pub const E_OUTOFMEMORY: i32 = -2147024882; // 0x8007000E
pub const E_INVALIDARG: i32 = -2147024809; // 0x80070057
pub const CLASS_E_NOAGGREGATION: i32 = -2147221232; // 0x80040110
pub const CLASS_E_CLASSNOTAVAILABLE: i32 = -2147221231; // 0x80040111
pub const VFW_E_INVALIDMEDIATYPE: i32 = -2147220992; // 0x80040200
pub const VFW_E_ALREADY_CONNECTED: i32 = -2147220988; // 0x80040204
pub const VFW_E_NO_ACCEPTABLE_TYPES: i32 = -2147220985; // 0x80040207
pub const VFW_E_NOT_CONNECTED: i32 = -2147220983; // 0x80040209
pub const VFW_E_NOT_STOPPED: i32 = -2147220956; // 0x80040224
pub const VFW_E_NOT_FOUND: i32 = -2147220969; // 0x80040217
pub const PROPSET_E_ID_NOTSUPPORTED: i32 = -2147023728; // 0x80070490

pub const CLSID_LANSTREAM_VIDEO: GUID = GUID {
    data1: 0xB842_F6E1,
    data2: 0x9D31,
    data3: 0x4E5C,
    data4: [0xA7, 0xF0, 0x19, 0xC8, 0xE3, 0x40, 0x50, 0x01],
};
pub const CLSID_LANSTREAM_AUDIO: GUID = GUID {
    data1: 0xB842_F6E1,
    data2: 0x9D31,
    data3: 0x4E5C,
    data4: [0xA7, 0xF0, 0x19, 0xC8, 0xE3, 0x40, 0x50, 0x02],
};
pub const CLSID_LANSTREAM_VIDEO_STR: &str = "{B842F6E1-9D31-4E5C-A7F0-19C8E3405001}";
pub const CLSID_LANSTREAM_AUDIO_STR: &str = "{B842F6E1-9D31-4E5C-A7F0-19C8E3405002}";
pub const VIDEO_FRIENDLY_NAME: &str = "LANStream Capture Card";
pub const AUDIO_FRIENDLY_NAME: &str = "LANStream Capture Card";
pub const LEGACY_AUDIO_FRIENDLY_NAME: &str = "LANStream Audio (Capture Card)";

// -------------------------------------------------------------------------
// Multi-profile slots (P1/P2/P3): one DLL serves three video + audio CLSID pairs.
//
// Slot 1 is the legacy Capture Card and MUST keep the original CLSIDs and
// names, because `check_vcam_registered` / the installer / existing OBS and
// TikTok configs depend on them. Slots 2 and 3 use distinct CLSIDs and names
// that intentionally do NOT contain the legacy "LANStream Capture Card" as a
// substring: tiktokTP resolves a saved camera by exact id/name and then falls
// back to substring matching, so a name like "LANStream Capture Card P2" could
// silently resolve to the P1 camera when P2 is unavailable.
// -------------------------------------------------------------------------
pub const CLSID_LANSTREAM_VIDEO_P2: GUID = GUID {
    data1: 0xB842_F6E1,
    data2: 0x9D31,
    data3: 0x4E5C,
    data4: [0xA7, 0xF0, 0x19, 0xC8, 0xE3, 0x40, 0x50, 0x03],
};
pub const CLSID_LANSTREAM_AUDIO_P2: GUID = GUID {
    data1: 0xB842_F6E1,
    data2: 0x9D31,
    data3: 0x4E5C,
    data4: [0xA7, 0xF0, 0x19, 0xC8, 0xE3, 0x40, 0x50, 0x04],
};
pub const CLSID_LANSTREAM_VIDEO_P3: GUID = GUID {
    data1: 0xB842_F6E1,
    data2: 0x9D31,
    data3: 0x4E5C,
    data4: [0xA7, 0xF0, 0x19, 0xC8, 0xE3, 0x40, 0x50, 0x05],
};
pub const CLSID_LANSTREAM_AUDIO_P3: GUID = GUID {
    data1: 0xB842_F6E1,
    data2: 0x9D31,
    data3: 0x4E5C,
    data4: [0xA7, 0xF0, 0x19, 0xC8, 0xE3, 0x40, 0x50, 0x06],
};
pub const CLSID_LANSTREAM_VIDEO_STR_P2: &str = "{B842F6E1-9D31-4E5C-A7F0-19C8E3405003}";
pub const CLSID_LANSTREAM_AUDIO_STR_P2: &str = "{B842F6E1-9D31-4E5C-A7F0-19C8E3405004}";
pub const CLSID_LANSTREAM_VIDEO_STR_P3: &str = "{B842F6E1-9D31-4E5C-A7F0-19C8E3405005}";
pub const CLSID_LANSTREAM_AUDIO_STR_P3: &str = "{B842F6E1-9D31-4E5C-A7F0-19C8E3405006}";
pub const VIDEO_FRIENDLY_NAME_P2: &str = "LANStream Capture P2";
pub const VIDEO_FRIENDLY_NAME_P3: &str = "LANStream Capture P3";
pub const AUDIO_FRIENDLY_NAME_P2: &str = "LANStream Capture P2";
pub const AUDIO_FRIENDLY_NAME_P3: &str = "LANStream Capture P3";

#[derive(Clone, Copy)]
pub struct LANStreamSlotInfo {
    /// 1-based profile slot: P1 = 1 (legacy names), P2 = 2, P3 = 3.
    pub slot: u8,
    pub video_clsid: GUID,
    pub audio_clsid: GUID,
    pub video_clsid_str: &'static str,
    pub audio_clsid_str: &'static str,
    pub video_friendly_name: &'static str,
    pub audio_friendly_name: &'static str,
}

/// Complete registry / class-factory table for the three LANStream profiles.
/// Index 0 is the legacy Capture Card and must never be reordered or renamed.
pub const LANSTREAM_SLOTS: [LANStreamSlotInfo; 3] = [
    LANStreamSlotInfo {
        slot: 1,
        video_clsid: CLSID_LANSTREAM_VIDEO,
        audio_clsid: CLSID_LANSTREAM_AUDIO,
        video_clsid_str: CLSID_LANSTREAM_VIDEO_STR,
        audio_clsid_str: CLSID_LANSTREAM_AUDIO_STR,
        video_friendly_name: VIDEO_FRIENDLY_NAME,
        audio_friendly_name: AUDIO_FRIENDLY_NAME,
    },
    LANStreamSlotInfo {
        slot: 2,
        video_clsid: CLSID_LANSTREAM_VIDEO_P2,
        audio_clsid: CLSID_LANSTREAM_AUDIO_P2,
        video_clsid_str: CLSID_LANSTREAM_VIDEO_STR_P2,
        audio_clsid_str: CLSID_LANSTREAM_AUDIO_STR_P2,
        video_friendly_name: VIDEO_FRIENDLY_NAME_P2,
        audio_friendly_name: AUDIO_FRIENDLY_NAME_P2,
    },
    LANStreamSlotInfo {
        slot: 3,
        video_clsid: CLSID_LANSTREAM_VIDEO_P3,
        audio_clsid: CLSID_LANSTREAM_AUDIO_P3,
        video_clsid_str: CLSID_LANSTREAM_VIDEO_STR_P3,
        audio_clsid_str: CLSID_LANSTREAM_AUDIO_STR_P3,
        video_friendly_name: VIDEO_FRIENDLY_NAME_P3,
        audio_friendly_name: AUDIO_FRIENDLY_NAME_P3,
    },
];

/// Maps a filter CLSID to `(slot, is_audio)`. Slots are 1-based (P1=1, P2=2, P3=3).
pub fn slot_for_filter_clsid(clsid: &GUID) -> Option<(u8, bool)> {
    for info in LANSTREAM_SLOTS.iter() {
        if *clsid == info.video_clsid {
            return Some((info.slot, false));
        }
        if *clsid == info.audio_clsid {
            return Some((info.slot, true));
        }
    }
    None
}

/// Registration info for a slot; unknown values fall back to the legacy P1 slot
/// so a bad internal value can never break the existing Capture Card.
pub fn slot_info(slot: u8) -> LANStreamSlotInfo {
    LANSTREAM_SLOTS
        .iter()
        .find(|info| info.slot == slot)
        .copied()
        .unwrap_or(LANSTREAM_SLOTS[0])
}

pub const CLSID_VIDEO_INPUT_CATEGORY: GUID = GUID {
    data1: 0x860B_B310,
    data2: 0x5D01,
    data3: 0x11D0,
    data4: [0xBD, 0x3B, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
};
pub const CLSID_AUDIO_INPUT_CATEGORY: GUID = GUID {
    data1: 0x33D9_A762,
    data2: 0x90C8,
    data3: 0x11D0,
    data4: [0xBD, 0x43, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
};
pub const CLSID_FILTER_MAPPER2: GUID = GUID {
    data1: 0xCDA4_2200,
    data2: 0xBD88,
    data3: 0x11D0,
    data4: [0xBD, 0x4E, 0x00, 0xA0, 0xC9, 0x11, 0xCE, 0x86],
};
pub const CLSID_MEMORY_ALLOCATOR: GUID = GUID {
    data1: 0x1E65_1CC0,
    data2: 0xB199,
    data3: 0x11D0,
    data4: [0x82, 0x12, 0x00, 0xC0, 0x4F, 0xC3, 0x2C, 0x45],
};

pub const IID_IUNKNOWN: GUID = GUID {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
pub const IID_ICLASS_FACTORY: GUID = GUID {
    data1: 0x0000_0001,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
pub const IID_IPERSIST: GUID = GUID {
    data1: 0x0000_010C,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
pub const IID_IMEDIA_FILTER: GUID = GUID {
    data1: 0x56A8_6899,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IBASE_FILTER: GUID = GUID {
    data1: 0x56A8_6895,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IPIN: GUID = GUID {
    data1: 0x56A8_6891,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IENUM_PINS: GUID = GUID {
    data1: 0x56A8_6892,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IENUM_MEDIA_TYPES: GUID = GUID {
    data1: 0x89C3_1040,
    data2: 0x849B,
    data3: 0x11CE,
    data4: [0xB1, 0x03, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IMEM_INPUT_PIN: GUID = GUID {
    data1: 0x56A8_689D,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IMEM_ALLOCATOR: GUID = GUID {
    data1: 0x56A8_689C,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IAM_STREAM_CONFIG: GUID = GUID {
    data1: 0xC6E1_3340,
    data2: 0x30AC,
    data3: 0x11D0,
    data4: [0xA1, 0x8C, 0x00, 0xA0, 0xC9, 0x11, 0x89, 0x56],
};
pub const IID_IKS_PROPERTY_SET: GUID = GUID {
    data1: 0x31EF_AC30,
    data2: 0x515C,
    data3: 0x11D0,
    data4: [0xA9, 0xAA, 0x00, 0xAA, 0x00, 0x61, 0xBE, 0x93],
};
pub const IID_IAM_FILTER_MISC_FLAGS: GUID = GUID {
    data1: 0x2DD7_4950,
    data2: 0xA890,
    data3: 0x11D1,
    data4: [0xAB, 0xE8, 0x00, 0xA0, 0xC9, 0x05, 0xF3, 0x75],
};
pub const IID_IQUALITY_CONTROL: GUID = GUID {
    data1: 0x56A8_68A5,
    data2: 0x0AD4,
    data3: 0x11CE,
    data4: [0xB0, 0x3A, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const IID_IAM_BUFFER_NEGOTIATION: GUID = GUID {
    data1: 0x56ED_71A0,
    data2: 0xAF5F,
    data3: 0x11D0,
    data4: [0xB3, 0xF0, 0x00, 0xAA, 0x00, 0x37, 0x61, 0xC5],
};
pub const IID_IFILTER_MAPPER2: GUID = GUID {
    data1: 0xB79B_B0B0,
    data2: 0x33C1,
    data3: 0x11D1,
    data4: [0xAB, 0xE1, 0x00, 0xA0, 0xC9, 0x05, 0xF3, 0x75],
};
pub const IID_IAM_VIDEO_PROC_AMP: GUID = GUID {
    data1: 0xC6E1_3360,
    data2: 0x30AC,
    data3: 0x11D0,
    data4: [0xA1, 0x8C, 0x00, 0xA0, 0xC9, 0x11, 0x89, 0x56],
};

pub const AMPROPSETID_PIN: GUID = GUID {
    data1: 0x9B00_F101,
    data2: 0x1567,
    data3: 0x11D1,
    data4: [0xB3, 0xF1, 0x00, 0xAA, 0x00, 0x37, 0x61, 0xC5],
};
pub const PIN_CATEGORY_CAPTURE: GUID = GUID {
    data1: 0xFB6C_4281,
    data2: 0x0353,
    data3: 0x11D1,
    data4: [0x90, 0x5F, 0x00, 0x00, 0xC0, 0xCC, 0x16, 0xBA],
};

pub const MEDIATYPE_VIDEO: GUID = GUID {
    data1: 0x7364_6976, // "vids"
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};
pub const MEDIATYPE_AUDIO: GUID = GUID {
    data1: 0x7364_7561, // "auds"
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};

pub const MEDIASUBTYPE_NV12: GUID = GUID {
    data1: 0x3231_564E, // "NV12"
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};
pub const MEDIASUBTYPE_YUY2: GUID = GUID {
    data1: 0x3259_5559, // "YUY2"
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};
pub const MEDIASUBTYPE_RGB32: GUID = GUID {
    data1: 0xE436_EB7E,
    data2: 0x524F,
    data3: 0x11CE,
    data4: [0x9F, 0x53, 0x00, 0x20, 0xAF, 0x0B, 0xA7, 0x70],
};
pub const MEDIASUBTYPE_MJPG: GUID = GUID {
    data1: 0x4750_4A4D, // "MJPG"
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};
pub const MEDIASUBTYPE_PCM: GUID = GUID {
    data1: 0x0000_0001,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};

pub const FORMAT_VIDEO_INFO: GUID = GUID {
    data1: 0x0558_9F80,
    data2: 0xC356,
    data3: 0x11CE,
    data4: [0xBF, 0x01, 0x00, 0xAA, 0x00, 0x55, 0x59, 0x5A],
};
pub const FORMAT_VIDEO_INFO2: GUID = GUID {
    data1: 0xF72A_76A0,
    data2: 0xEB0A,
    data3: 0x11D0,
    data4: [0xAC, 0xE4, 0x00, 0x00, 0xC0, 0xCC, 0x16, 0xBA],
};
pub const FORMAT_WAVE_FORMAT_EX: GUID = GUID {
    data1: 0x0558_9F81,
    data2: 0xC356,
    data3: 0x11CE,
    data4: [0xBF, 0x01, 0x00, 0xAA, 0x00, 0x55, 0x59, 0x5A],
};
pub const GUID_NULL: GUID = GUID {
    data1: 0,
    data2: 0,
    data3: 0,
    data4: [0; 8],
};

pub const FOURCC_NV12: u32 = 0x3231_564E;
pub const FOURCC_YUY2: u32 = 0x3259_5559;
pub const FOURCC_MJPG: u32 = 0x4750_4A4D;
pub const BI_RGB: u32 = 0;
pub const WAVE_FORMAT_PCM: u16 = 1;

pub const PINDIR_INPUT: i32 = 0;
pub const PINDIR_OUTPUT: i32 = 1;
pub const FILTER_STATE_STOPPED: i32 = 0;
pub const FILTER_STATE_PAUSED: i32 = 1;
pub const FILTER_STATE_RUNNING: i32 = 2;
pub const AM_FILTER_MISC_FLAGS_IS_SOURCE: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SIZE {
    pub cx: i32,
    pub cy: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BITMAPINFOHEADER {
    pub biSize: u32,
    pub biWidth: i32,
    pub biHeight: i32,
    pub biPlanes: u16,
    pub biBitCount: u16,
    pub biCompression: u32,
    pub biSizeImage: u32,
    pub biXPelsPerMeter: i32,
    pub biYPelsPerMeter: i32,
    pub biClrUsed: u32,
    pub biClrImportant: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VIDEOINFOHEADER {
    pub rcSource: RECT,
    pub rcTarget: RECT,
    pub dwBitRate: u32,
    pub dwBitErrorRate: u32,
    pub AvgTimePerFrame: i64,
    pub bmiHeader: BITMAPINFOHEADER,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VIDEOINFOHEADER2 {
    pub rcSource: RECT,
    pub rcTarget: RECT,
    pub dwBitRate: u32,
    pub dwBitErrorRate: u32,
    pub AvgTimePerFrame: i64,
    pub dwInterlaceFlags: u32,
    pub dwCopyProtectFlags: u32,
    pub dwPictAspectRatioX: u32,
    pub dwPictAspectRatioY: u32,
    pub dwControlFlags: u32,
    pub dwReserved2: u32,
    pub bmiHeader: BITMAPINFOHEADER,
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct WAVEFORMATEX {
    pub wFormatTag: u16,
    pub nChannels: u16,
    pub nSamplesPerSec: u32,
    pub nAvgBytesPerSec: u32,
    pub nBlockAlign: u16,
    pub wBitsPerSample: u16,
    pub cbSize: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AM_MEDIA_TYPE {
    pub majortype: GUID,
    pub subtype: GUID,
    pub bFixedSizeSamples: i32,
    pub bTemporalCompression: i32,
    pub lSampleSize: u32,
    pub formattype: GUID,
    pub pUnk: *mut c_void,
    pub cbFormat: u32,
    pub pbFormat: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PIN_INFO {
    pub pFilter: *mut c_void,
    pub dir: i32,
    pub achName: [u16; 128],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct FILTER_INFO {
    pub achName: [u16; 128],
    pub pGraph: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ALLOCATOR_PROPERTIES {
    pub cBuffers: i32,
    pub cbBuffer: i32,
    pub cbAlign: i32,
    pub cbPrefix: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VIDEO_STREAM_CONFIG_CAPS {
    pub guid: GUID,
    pub VideoStandard: u32,
    pub InputSize: SIZE,
    pub MinCroppingSize: SIZE,
    pub MaxCroppingSize: SIZE,
    pub CropGranularityX: i32,
    pub CropGranularityY: i32,
    pub CropAlignX: i32,
    pub CropAlignY: i32,
    pub MinOutputSize: SIZE,
    pub MaxOutputSize: SIZE,
    pub OutputGranularityX: i32,
    pub OutputGranularityY: i32,
    pub StretchTapsX: i32,
    pub StretchTapsY: i32,
    pub ShrinkTapsX: i32,
    pub ShrinkTapsY: i32,
    pub MinFrameInterval: i64,
    pub MaxFrameInterval: i64,
    pub MinBitsPerSecond: i32,
    pub MaxBitsPerSecond: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AUDIO_STREAM_CONFIG_CAPS {
    pub guid: GUID,
    pub MinimumChannels: u32,
    pub MaximumChannels: u32,
    pub ChannelsGranularity: u32,
    pub MinimumBitsPerSample: u32,
    pub MaximumBitsPerSample: u32,
    pub BitsPerSampleGranularity: u32,
    pub MinimumSampleFrequency: u32,
    pub MaximumSampleFrequency: u32,
    pub SampleFrequencyGranularity: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct REGPINTYPES {
    pub clsMajorType: *const GUID,
    pub clsMinorType: *const GUID,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct REGFILTERPINS2 {
    pub dwFlags: u32,
    pub cInstances: u32,
    pub nMediaTypes: u32,
    pub lpMediaType: *const REGPINTYPES,
    pub nMediums: u32,
    pub lpMedium: *const c_void,
    pub clsPinCategory: *const GUID,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct REGFILTER2 {
    pub dwVersion: u32,
    pub dwMerit: u32,
    pub cPins2: u32,
    pub rgPins2: *const REGFILTERPINS2,
}

const _: () = assert!(size_of::<AM_MEDIA_TYPE>() == 88);
const _: () = assert!(size_of::<PIN_INFO>() == 272);
const _: () = assert!(size_of::<FILTER_INFO>() == 264);
const _: () = assert!(size_of::<VIDEOINFOHEADER>() == 88);
const _: () = assert!(size_of::<VIDEOINFOHEADER2>() == 112);
const _: () = assert!(size_of::<BITMAPINFOHEADER>() == 40);
const _: () = assert!(size_of::<WAVEFORMATEX>() == 18);
const _: () = assert!(size_of::<VIDEO_STREAM_CONFIG_CAPS>() == 128);
const _: () = assert!(size_of::<AUDIO_STREAM_CONFIG_CAPS>() == 52);
const _: () = assert!(size_of::<ALLOCATOR_PROPERTIES>() == 16);
const _: () = assert!(size_of::<REGPINTYPES>() == 16);
const _: () = assert!(size_of::<REGFILTERPINS2>() == 48);
const _: () = assert!(size_of::<REGFILTER2>() == 24);

#[repr(C)]
pub struct IClassFactoryVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub CreateInstance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub LockServer: unsafe extern "system" fn(*mut c_void, i32) -> i32,
}

#[repr(C)]
pub struct IBaseFilterVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub GetClassID: unsafe extern "system" fn(*mut c_void, *mut GUID) -> i32,
    pub Stop: unsafe extern "system" fn(*mut c_void) -> i32,
    pub Pause: unsafe extern "system" fn(*mut c_void) -> i32,
    pub Run: unsafe extern "system" fn(*mut c_void, i64) -> i32,
    pub GetState: unsafe extern "system" fn(*mut c_void, u32, *mut i32) -> i32,
    pub SetSyncSource: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    pub GetSyncSource: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    pub EnumPins: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    pub FindPin: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    pub QueryFilterInfo: unsafe extern "system" fn(*mut c_void, *mut FILTER_INFO) -> i32,
    pub JoinFilterGraph: unsafe extern "system" fn(*mut c_void, *mut c_void, *const u16) -> i32,
    pub QueryVendorInfo: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32,
}

#[repr(C)]
pub struct IAMFilterMiscFlagsVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub GetMiscFlags: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
pub struct IPinVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Connect: unsafe extern "system" fn(*mut c_void, *mut c_void, *const AM_MEDIA_TYPE) -> i32,
    pub ReceiveConnection: unsafe extern "system" fn(*mut c_void, *mut c_void, *const AM_MEDIA_TYPE) -> i32,
    pub Disconnect: unsafe extern "system" fn(*mut c_void) -> i32,
    pub ConnectedTo: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    pub ConnectionMediaType: unsafe extern "system" fn(*mut c_void, *mut AM_MEDIA_TYPE) -> i32,
    pub QueryPinInfo: unsafe extern "system" fn(*mut c_void, *mut PIN_INFO) -> i32,
    pub QueryDirection: unsafe extern "system" fn(*mut c_void, *mut i32) -> i32,
    pub QueryId: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32,
    pub QueryAccept: unsafe extern "system" fn(*mut c_void, *const AM_MEDIA_TYPE) -> i32,
    pub EnumMediaTypes: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    pub QueryInternalConnections: unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut u32) -> i32,
    pub EndOfStream: unsafe extern "system" fn(*mut c_void) -> i32,
    pub BeginFlush: unsafe extern "system" fn(*mut c_void) -> i32,
    pub EndFlush: unsafe extern "system" fn(*mut c_void) -> i32,
    pub NewSegment: unsafe extern "system" fn(*mut c_void, i64, i64, f64) -> i32,
}

#[repr(C)]
pub struct IAMStreamConfigVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub SetFormat: unsafe extern "system" fn(*mut c_void, *const AM_MEDIA_TYPE) -> i32,
    pub GetFormat: unsafe extern "system" fn(*mut c_void, *mut *mut AM_MEDIA_TYPE) -> i32,
    pub GetNumberOfCapabilities: unsafe extern "system" fn(*mut c_void, *mut i32, *mut i32) -> i32,
    pub GetStreamCaps: unsafe extern "system" fn(*mut c_void, i32, *mut *mut AM_MEDIA_TYPE, *mut u8) -> i32,
}

#[repr(C)]
pub struct IKsPropertySetVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Set: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut c_void, u32, *mut c_void, u32) -> i32,
    pub Get: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut c_void, u32, *mut c_void, u32, *mut u32) -> i32,
    pub QuerySupported: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut u32) -> i32,
}

#[repr(C)]
pub struct IQualityControlVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Notify: unsafe extern "system" fn(*mut c_void, *mut c_void, i64) -> i32,
    pub SetSink: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
}

#[repr(C)]
pub struct IAMBufferNegotiationVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub SuggestAllocatorProperties: unsafe extern "system" fn(*mut c_void, *const ALLOCATOR_PROPERTIES) -> i32,
    pub GetAllocatorProperties: unsafe extern "system" fn(*mut c_void, *mut ALLOCATOR_PROPERTIES) -> i32,
}

#[repr(C)]
pub struct IAMVideoProcAmpVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub GetRange: unsafe extern "system" fn(
        *mut c_void,
        i32,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut i32,
        *mut i32,
    ) -> i32,
    pub Set: unsafe extern "system" fn(*mut c_void, i32, i32, i32) -> i32,
    pub Get: unsafe extern "system" fn(*mut c_void, i32, *mut i32, *mut i32) -> i32,
}

#[repr(C)]
pub struct IEnumPinsVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Next: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void, *mut u32) -> i32,
    pub Skip: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    pub Reset: unsafe extern "system" fn(*mut c_void) -> i32,
    pub Clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
}

#[repr(C)]
pub struct IEnumMediaTypesVtbl {
    pub QueryInterface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    pub AddRef: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Release: unsafe extern "system" fn(*mut c_void) -> u32,
    pub Next: unsafe extern "system" fn(*mut c_void, u32, *mut *mut AM_MEDIA_TYPE, *mut u32) -> i32,
    pub Skip: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    pub Reset: unsafe extern "system" fn(*mut c_void) -> i32,
    pub Clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
}

#[link(name = "ole32")]
extern "system" {
    pub fn CoInitializeEx(pvReserved: *const c_void, dwCoInit: u32) -> i32;
    pub fn CoUninitialize();
    pub fn CoCreateInstance(
        rclsid: *const GUID,
        pUnkOuter: *const c_void,
        dwClsContext: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32;
    pub fn CoTaskMemAlloc(cb: usize) -> *mut c_void;
    pub fn CoTaskMemFree(pv: *mut c_void);
}

#[inline]
pub unsafe fn com_add_ref(obj: *mut c_void) -> u32 {
    if obj.is_null() {
        return 0;
    }
    let vt = *(obj as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vt.add(1));
    f(obj)
}

#[inline]
pub unsafe fn com_release(obj: *mut c_void) -> u32 {
    if obj.is_null() {
        return 0;
    }
    let vt = *(obj as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vt.add(2));
    f(obj)
}

#[inline]
pub unsafe fn com_query_interface(obj: *mut c_void, iid: *const GUID, ppv: *mut *mut c_void) -> i32 {
    if obj.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let vt = *(obj as *const *const *const c_void);
    let f: extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 =
        std::mem::transmute(*vt.add(0));
    f(obj, iid, ppv)
}

pub unsafe fn alloc_co_task_wide(s: &str) -> *mut u16 {
    let utf16: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = utf16.len() * 2;
    let mem = CoTaskMemAlloc(bytes) as *mut u16;
    if !mem.is_null() {
        copy_nonoverlapping(utf16.as_ptr(), mem, utf16.len());
    }
    mem
}

pub unsafe fn free_media_type(mt: &mut AM_MEDIA_TYPE) {
    if mt.cbFormat != 0 && !mt.pbFormat.is_null() {
        CoTaskMemFree(mt.pbFormat as *mut c_void);
        mt.pbFormat = null_mut();
        mt.cbFormat = 0;
    }
    if !mt.pUnk.is_null() {
        com_release(mt.pUnk);
        mt.pUnk = null_mut();
    }
}

pub unsafe fn delete_media_type(mt: *mut AM_MEDIA_TYPE) {
    if !mt.is_null() {
        free_media_type(&mut *mt);
        CoTaskMemFree(mt as *mut c_void);
    }
}

pub unsafe fn copy_media_type(dst: *mut AM_MEDIA_TYPE, src: &AM_MEDIA_TYPE) -> i32 {
    if dst.is_null() {
        return E_POINTER;
    }
    *dst = *src;
    (*dst).pUnk = null_mut();
    (*dst).pbFormat = null_mut();
    if src.cbFormat > 0 && !src.pbFormat.is_null() {
        let buf = CoTaskMemAlloc(src.cbFormat as usize) as *mut u8;
        if buf.is_null() {
            (*dst).cbFormat = 0;
            return E_OUTOFMEMORY;
        }
        copy_nonoverlapping(src.pbFormat, buf, src.cbFormat as usize);
        (*dst).pbFormat = buf;
    } else {
        (*dst).cbFormat = 0;
    }
    if !src.pUnk.is_null() {
        com_add_ref(src.pUnk);
        (*dst).pUnk = src.pUnk;
    }
    S_OK
}

pub unsafe fn create_video_media_type(
    width: u32,
    height: u32,
    fps: u32,
    subtype: GUID,
    bi_height_raw: i32,
) -> Result<*mut AM_MEDIA_TYPE, i32> {
    let mt = CoTaskMemAlloc(size_of::<AM_MEDIA_TYPE>()) as *mut AM_MEDIA_TYPE;
    if mt.is_null() {
        return Err(E_OUTOFMEMORY);
    }
    let vih = CoTaskMemAlloc(size_of::<VIDEOINFOHEADER>()) as *mut VIDEOINFOHEADER;
    if vih.is_null() {
        CoTaskMemFree(mt as *mut c_void);
        return Err(E_OUTOFMEMORY);
    }
    *mt = zeroed();
    *vih = zeroed();

    let abs_h = height.max(2) as usize;
    let w = width.max(2) as usize;
    let (bit_count, compression, size_image) = if subtype == MEDIASUBTYPE_NV12 {
        (12u16, FOURCC_NV12, (w * abs_h * 3) / 2)
    } else if subtype == MEDIASUBTYPE_YUY2 {
        (16u16, FOURCC_YUY2, w * abs_h * 2)
    } else if subtype == MEDIASUBTYPE_MJPG {
        (24u16, FOURCC_MJPG, w * abs_h * 2)
    } else {
        (32u16, BI_RGB, w * abs_h * 4)
    };
    let effective_fps = fps.clamp(10, 240);
    let interval = 10_000_000i64 / effective_fps as i64;
    let bitrate = ((size_image as u64).saturating_mul(8).saturating_mul(effective_fps as u64))
        .min(u32::MAX as u64) as u32;

    (*vih).rcSource = RECT {
        left: 0,
        top: 0,
        right: width as i32,
        bottom: abs_h as i32,
    };
    (*vih).rcTarget = (*vih).rcSource;
    (*vih).dwBitRate = bitrate;
    (*vih).AvgTimePerFrame = interval;
    (*vih).bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width as i32,
        biHeight: if bi_height_raw != 0 {
            bi_height_raw
        } else {
            abs_h as i32
        },
        biPlanes: 1,
        biBitCount: bit_count,
        biCompression: compression,
        biSizeImage: size_image as u32,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    (*mt).majortype = MEDIATYPE_VIDEO;
    (*mt).subtype = subtype;
    (*mt).bFixedSizeSamples = 1;
    (*mt).bTemporalCompression = 0;
    (*mt).lSampleSize = size_image as u32;
    (*mt).formattype = FORMAT_VIDEO_INFO;
    (*mt).pUnk = null_mut();
    (*mt).cbFormat = size_of::<VIDEOINFOHEADER>() as u32;
    (*mt).pbFormat = vih as *mut u8;
    Ok(mt)
}

pub unsafe fn create_audio_media_type(sample_rate: u32, channels: u16) -> Result<*mut AM_MEDIA_TYPE, i32> {
    let mt = CoTaskMemAlloc(size_of::<AM_MEDIA_TYPE>()) as *mut AM_MEDIA_TYPE;
    if mt.is_null() {
        return Err(E_OUTOFMEMORY);
    }
    let wfx = CoTaskMemAlloc(size_of::<WAVEFORMATEX>()) as *mut WAVEFORMATEX;
    if wfx.is_null() {
        CoTaskMemFree(mt as *mut c_void);
        return Err(E_OUTOFMEMORY);
    }
    *mt = zeroed();
    let block_align = channels * 2;
    let avg_bps = sample_rate * block_align as u32;
    *wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: avg_bps,
        nBlockAlign: block_align,
        wBitsPerSample: 16,
        cbSize: 0,
    };

    (*mt).majortype = MEDIATYPE_AUDIO;
    (*mt).subtype = MEDIASUBTYPE_PCM;
    (*mt).bFixedSizeSamples = 1;
    (*mt).bTemporalCompression = 0;
    (*mt).lSampleSize = block_align as u32;
    (*mt).formattype = FORMAT_WAVE_FORMAT_EX;
    (*mt).pUnk = null_mut();
    (*mt).cbFormat = size_of::<WAVEFORMATEX>() as u32;
    (*mt).pbFormat = wfx as *mut u8;
    Ok(mt)
}
