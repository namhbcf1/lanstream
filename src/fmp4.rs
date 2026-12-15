use lanstream_shm::{VIDEO_CODEC_H264, VIDEO_CODEC_HEVC};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitstreamCodec {
    H264,
    Hevc,
}

impl BitstreamCodec {
    pub fn from_shm_codec(c: u32) -> Option<Self> {
        match c {
            VIDEO_CODEC_H264 => Some(Self::H264),
            VIDEO_CODEC_HEVC => Some(Self::Hevc),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4TrackConfig {
    pub codec: BitstreamCodec,
    pub width: u32,
    pub height: u32,
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub audio_specific_config: [u8; 2],
}

#[derive(Debug, Clone)]
pub struct VideoSample {
    pub avcc_payload: Vec<u8>,
    pub duration_90k: u32,
    pub is_keyframe: bool,
}

#[derive(Debug, Clone)]
pub struct ParsedAccessUnit {
    pub codec: BitstreamCodec,
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub is_keyframe: bool,
    pub length_prefixed_nals: Vec<u8>,
}

/// Splits an Annex-B byte stream (`00 00 01` or `00 00 00 01`) into NAL slices (without start codes).
pub fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::with_capacity(8);
    let n = data.len();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;

    while i + 2 < n {
        if data[i] != 0 {
            if let Some(rel) = data[i + 1..n - 2].iter().position(|&b| b == 0) {
                i += 1 + rel;
                continue;
            }
            break;
        }
        if data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(prev) = nal_start {
                let mut end = i;
                while end > prev && data[end - 1] == 0 && (i - end) < 1 {
                    end -= 1;
                }
                if end > prev {
                    out.push(&data[prev..end]);
                }
            }
            i += 3;
            nal_start = Some(i);
            continue;
        }
        if i + 3 < n && data[i + 1] == 0 && data[i + 2] == 0 && data[i + 3] == 1 {
            if let Some(prev) = nal_start {
                if i > prev {
                    out.push(&data[prev..i]);
                }
            }
            i += 4;
            nal_start = Some(i);
            continue;
        }
        i += 1;
    }

    if let Some(prev) = nal_start {
        if prev < n {
            out.push(&data[prev..n]);
        }
    }
    out
}

/// Converts a single compressed Annex-B frame from FFmpeg `AVPacket` into length-prefixed MP4 NALs
/// while extracting VPS/SPS/PPS and keyframe flags.
pub fn parse_access_unit(codec: BitstreamCodec, annexb: &[u8]) -> Option<ParsedAccessUnit> {
    let nals = split_annexb_nals(annexb);
    if nals.is_empty() {
        return None;
    }

    let mut vps = None;
    let mut sps = None;
    let mut pps = None;
    let mut is_keyframe = false;
    let mut out_bytes = Vec::with_capacity(annexb.len() + 16);

    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        match codec {
            BitstreamCodec::H264 => {
                let ntype = nal[0] & 0x1F;
                match ntype {
                    7 => sps = Some(nal.to_vec()),
                    8 => pps = Some(nal.to_vec()),
                    9 => {} // AUD skipped for clean ISO BMFF samples
                    _ => {
                        if ntype == 5 {
                            is_keyframe = true;
                        }
                        out_bytes.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        out_bytes.extend_from_slice(nal);
                    }
                }
            }
            BitstreamCodec::Hevc => {
                let ntype = (nal[0] >> 1) & 0x3F;
                match ntype {
                    32 => vps = Some(nal.to_vec()),
                    33 => sps = Some(nal.to_vec()),
                    34 => pps = Some(nal.to_vec()),
                    35 => {} // AUD
                    _ => {
                        if (16..=21).contains(&ntype) {
                            is_keyframe = true;
                        }
                        out_bytes.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        out_bytes.extend_from_slice(nal);
                    }
                }
            }
        }
    }

    if out_bytes.is_empty() {
        return None;
    }

    Some(ParsedAccessUnit {
        codec,
        vps,
        sps,
        pps,
        is_keyframe,
        length_prefixed_nals: out_bytes,
    })
}

fn unescape_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut rbsp = Vec::with_capacity(nal.len());
    let mut i = 0usize;
    while i < nal.len() {
        if i + 2 < nal.len() && nal[i] == 0 && nal[i + 1] == 0 && nal[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
        } else {
            rbsp.push(nal[i]);
            i += 1;
        }
    }
    rbsp
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte_idx] >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        Some(((1u32 << zeros) - 1).saturating_add(suffix))
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let mag = ((code + 1) / 2) as i32;
        if (code & 1) == 0 {
            Some(-mag)
        } else {
            Some(mag)
        }
    }
}

fn skip_scaling_list(br: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = br.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
}

/// Parses coded dimensions and cropping rectangles from an H.264 SPS NAL (`0x67 ...`).
pub fn parse_h264_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1F) != 7 {
        return None;
    }
    let rbsp = unescape_rbsp(&sps_nal[1..]);
    if rbsp.len() < 3 {
        return None;
    }
    let profile_idc = rbsp[0];
    let mut br = BitReader::new(&rbsp[3..]);
    let _sps_id = br.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = br.read_bit()?;
        }
        let _bit_depth_luma = br.read_ue()?;
        let _bit_depth_chroma = br.read_ue()?;
        let _qpprime = br.read_bit()?;
        if br.read_bit()? != 0 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? != 0 {
                    skip_scaling_list(&mut br, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_m4 = br.read_ue()?;
    let poc_type = br.read_ue()?;
    if poc_type == 0 {
        let _log2_max_poc_lsb_m4 = br.read_ue()?;
    } else if poc_type == 1 {
        let _delta_pic_order = br.read_bit()?;
        let _offset_for_non_ref = br.read_se()?;
        let _offset_for_top_bottom = br.read_se()?;
        let num_ref_frames_in_poc = br.read_ue()?.min(256);
        for _ in 0..num_ref_frames_in_poc {
            let _ = br.read_se()?;
        }
    }
    let _max_num_ref_frames = br.read_ue()?;
    let _gaps = br.read_bit()?;

    let pic_width_in_mbs_m1 = br.read_ue()?;
    let pic_height_in_map_units_m1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive = br.read_bit()?;
    }
    let _direct_8x8 = br.read_bit()?;

    let (crop_l, crop_r, crop_t, crop_b) = if br.read_bit()? != 0 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 0 {
        chroma_format_idc
    } else {
        0
    };
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        0 => (1, 2 - frame_mbs_only_flag),
        1 => (2, 2 * (2 - frame_mbs_only_flag)),
        2 => (2, 2 - frame_mbs_only_flag),
        3 => (1, 2 - frame_mbs_only_flag),
        _ => (1, 2 - frame_mbs_only_flag),
    };

    let raw_w = (pic_width_in_mbs_m1 + 1).saturating_mul(16);
    let raw_h = (2 - frame_mbs_only_flag)
        .saturating_mul(pic_height_in_map_units_m1 + 1)
        .saturating_mul(16);
    let w = raw_w.saturating_sub((crop_l + crop_r).saturating_mul(crop_unit_x));
    let h = raw_h.saturating_sub((crop_t + crop_b).saturating_mul(crop_unit_y));
    if w >= 16 && h >= 16 {
        Some((w, h))
    } else {
        None
    }
}

/// Parses coded width and height from an HEVC SPS NAL (`(sps[0] >> 1) & 0x3F == 33`).
pub fn parse_hevc_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    if sps_nal.len() < 4 || ((sps_nal[0] >> 1) & 0x3F) != 33 {
        return None;
    }
    let rbsp = unescape_rbsp(&sps_nal[2..]);
    let mut br = BitReader::new(&rbsp);
    let _vps_id = br.read_bits(4)?;
    let max_sub_layers_m1 = br.read_bits(3)?;
    let _temporal_id_nesting = br.read_bit()?;

    // profile_tier_level(1, max_sub_layers_m1)
    let _general_profile_space_tier_idc = br.read_bits(8)?;
    let _general_profile_compat_flags = br.read_bits(32)?;
    let _general_constraint_hi = br.read_bits(32)?;
    let _general_constraint_lo = br.read_bits(16)?;
    let _general_level_idc = br.read_bits(8)?;

    let mut sub_profile = [0u32; 8];
    let mut sub_level = [0u32; 8];
    let layers = (max_sub_layers_m1 as usize).min(7);
    for i in 0..layers {
        sub_profile[i] = br.read_bit()?;
        sub_level[i] = br.read_bit()?;
    }
    if max_sub_layers_m1 > 0 {
        for _ in max_sub_layers_m1..8 {
            let _ = br.read_bits(2)?;
        }
    }
    for i in 0..layers {
        if sub_profile[i] != 0 {
            let _ = br.read_bits(32)?;
            let _ = br.read_bits(32)?;
            let _ = br.read_bits(24)?;
        }
        if sub_level[i] != 0 {
            let _ = br.read_bits(8)?;
        }
    }

    let _sps_id = br.read_ue()?;
    let chroma = br.read_ue()?;
    if chroma == 3 {
        let _ = br.read_bit()?;
    }
    let width = br.read_ue()?;
    let height = br.read_ue()?;
    if width >= 16 && height >= 16 {
        Some((width, height))
    } else {
        None
    }
}

fn push_box(dst: &mut Vec<u8>, tag: &[u8; 4], build: impl FnOnce(&mut Vec<u8>)) {
    let start = dst.len();
    dst.extend_from_slice(&0u32.to_be_bytes());
    dst.extend_from_slice(tag);
    build(dst);
    let len = (dst.len() - start) as u32;
    dst[start..start + 4].copy_from_slice(&len.to_be_bytes());
}

fn push_full_box(
    dst: &mut Vec<u8>,
    tag: &[u8; 4],
    version: u8,
    flags: u32,
    build: impl FnOnce(&mut Vec<u8>),
) {
    push_box(dst, tag, |b| {
        b.push(version);
        b.push(((flags >> 16) & 0xFF) as u8);
        b.push(((flags >> 8) & 0xFF) as u8);
        b.push((flags & 0xFF) as u8);
        build(b);
    });
}

fn push_avcc_box(dst: &mut Vec<u8>, sps: &[u8], pps: &[u8]) {
    let prof = *sps.get(1).unwrap_or(&0x64);
    let compat = *sps.get(2).unwrap_or(&0x00);
    let level = *sps.get(3).unwrap_or(&0x2A);
    push_box(dst, b"avcC", |b| {
        b.push(1); // configurationVersion
        b.push(prof);
        b.push(compat);
        b.push(level);
        b.push(0xFF); // 4-byte NAL length prefix (`lengthSizeMinusOne = 3`)
        b.push(0xE1); // 1 SPS
        b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        b.extend_from_slice(sps);
        b.push(1); // 1 PPS
        b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        b.extend_from_slice(pps);
    });
}

fn push_hvcc_box(dst: &mut Vec<u8>, vps: &[u8], sps: &[u8], pps: &[u8]) {
    let arrays: Vec<(u8, &[u8])> = [
        (32u8, vps),
        (33u8, sps),
        (34u8, pps),
    ]
    .into_iter()
    .filter(|(_, s)| !s.is_empty())
    .collect();

    push_box(dst, b"hvcC", |b| {
        b.push(1); // configurationVersion
        b.push(0x01); // Main profile
        b.extend_from_slice(&0x6000_0000u32.to_be_bytes());
        b.extend_from_slice(&[0xB0, 0x00, 0x00, 0x00, 0x00, 0x00]); // constraint_indicator_flags
        b.push(120); // general_level_idc (4.0)
        b.extend_from_slice(&0xF000u16.to_be_bytes()); // min_spatial_segmentation_idc
        b.push(0xFC); // parallelismType
        b.push(0xFD); // chromaFormat = 4:2:0
        b.push(0xF8); // bitDepthLumaMinus8 = 0
        b.push(0xF8); // bitDepthChromaMinus8 = 0
        b.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate
        b.push(0x0F); // 4-byte lengthSizeMinusOne = 3
        b.push(arrays.len() as u8);
        for (ntype, payload) in arrays {
            b.push(0x80 | ntype);
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            b.extend_from_slice(payload);
        }
    });
}

fn push_identity_matrix(b: &mut Vec<u8>) {
    for val in [
        0x0001_0000u32,
        0,
        0,
        0,
        0x0001_0000,
        0,
        0,
        0,
        0x4000_0000,
    ] {
        b.extend_from_slice(&val.to_be_bytes());
    }
}

fn push_dinf_and_stbl_common_tail(stbl: &mut Vec<u8>) {
    for tag in [b"stts", b"stsc"] {
        push_full_box(stbl, tag, 0, 0, |b| {
            b.extend_from_slice(&0u32.to_be_bytes());
        });
    }
    push_full_box(stbl, b"stsz", 0, 0, |b| {
        b.extend_from_slice(&0u32.to_be_bytes()); // sample_size
        b.extend_from_slice(&0u32.to_be_bytes()); // sample_count
    });
    push_full_box(stbl, b"stco", 0, 0, |b| {
        b.extend_from_slice(&0u32.to_be_bytes());
    });
}

fn push_dinf(minf: &mut Vec<u8>) {
    push_box(minf, b"dinf", |dinf| {
        push_full_box(dinf, b"dref", 0, 0, |dref| {
            dref.extend_from_slice(&1u32.to_be_bytes());
            push_full_box(dref, b"url ", 0, 1, |_| {});
        });
    });
}

/// Builds the ISO BMFF initialization segment (`ftyp` + `moov`) defining Track 1 (Video) & Track 2 (AAC Audio).
pub fn build_fmp4_init_segment(cfg: &Fmp4TrackConfig) -> Vec<u8> {
    let mut out = Vec::with_capacity(1400);
    let major_brand = match cfg.codec {
        BitstreamCodec::H264 => b"avc1",
        BitstreamCodec::Hevc => b"hev1",
    };
    push_box(&mut out, b"ftyp", |b| {
        b.extend_from_slice(b"isom");
        b.extend_from_slice(&512u32.to_be_bytes());
        b.extend_from_slice(b"isom");
        b.extend_from_slice(b"iso6");
        b.extend_from_slice(b"mp42");
        b.extend_from_slice(major_brand);
    });

    push_box(&mut out, b"moov", |moov| {
        push_full_box(moov, b"mvhd", 0, 0, |b| {
            b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
            b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
            b.extend_from_slice(&1000u32.to_be_bytes()); // timescale
            b.extend_from_slice(&0u32.to_be_bytes()); // duration
            b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
            b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
            b.extend_from_slice(&[0u8; 10]); // reserved
            push_identity_matrix(b);
            b.extend_from_slice(&[0u8; 24]); // pre_defined
            b.extend_from_slice(&3u32.to_be_bytes()); // next_track_ID
        });

        // Track 1: Video (timescale = 90000)
        push_box(moov, b"trak", |trak| {
            push_full_box(trak, b"tkhd", 0, 0x0000_0003, |b| {
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&1u32.to_be_bytes()); // track_ID = 1
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes()); // duration
                b.extend_from_slice(&[0u8; 8]);
                b.extend_from_slice(&0u16.to_be_bytes()); // layer
                b.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
                b.extend_from_slice(&0u16.to_be_bytes()); // volume
                b.extend_from_slice(&0u16.to_be_bytes());
                push_identity_matrix(b);
                b.extend_from_slice(&(cfg.width << 16).to_be_bytes());
                b.extend_from_slice(&(cfg.height << 16).to_be_bytes());
            });
            push_box(trak, b"mdia", |mdia| {
                push_full_box(mdia, b"mdhd", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&90_000u32.to_be_bytes()); // 90kHz video timescale
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0x55C4u16.to_be_bytes()); // 'und'
                    b.extend_from_slice(&0u16.to_be_bytes());
                });
                push_full_box(mdia, b"hdlr", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(b"vide");
                    b.extend_from_slice(&[0u8; 12]);
                    b.extend_from_slice(b"VideoHandler\0");
                });
                push_box(mdia, b"minf", |minf| {
                    push_full_box(minf, b"vmhd", 0, 1, |b| {
                        b.extend_from_slice(&[0u8; 8]);
                    });
                    push_dinf(minf);
                    push_box(minf, b"stbl", |stbl| {
                        push_full_box(stbl, b"stsd", 0, 0, |stsd| {
                            stsd.extend_from_slice(&1u32.to_be_bytes());
                            let sample_tag = match cfg.codec {
                                BitstreamCodec::H264 => b"avc1",
                                BitstreamCodec::Hevc => b"hvc1",
                            };
                            push_box(stsd, sample_tag, |entry| {
                                entry.extend_from_slice(&[0u8; 6]);
                                entry.extend_from_slice(&1u16.to_be_bytes()); // data_ref_idx
                                entry.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
                                entry.extend_from_slice(&(cfg.width as u16).to_be_bytes());
                                entry.extend_from_slice(&(cfg.height as u16).to_be_bytes());
                                entry.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
                                entry.extend_from_slice(&0x0048_0000u32.to_be_bytes());
                                entry.extend_from_slice(&0u32.to_be_bytes());
                                entry.extend_from_slice(&1u16.to_be_bytes()); // frame_count
                                entry.extend_from_slice(&[0u8; 32]); // compressorname
                                entry.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
                                entry.extend_from_slice(&(-1i16).to_be_bytes());
                                match cfg.codec {
                                    BitstreamCodec::H264 => {
                                        push_avcc_box(entry, &cfg.sps, &cfg.pps);
                                    }
                                    BitstreamCodec::Hevc => {
                                        push_hvcc_box(entry, &cfg.vps, &cfg.sps, &cfg.pps);
                                    }
                                }
                            });
                        });
                        push_dinf_and_stbl_common_tail(stbl);
                    });
                });
            });
        });

        // Track 2: AAC-LC Audio (timescale = 48000)
        push_box(moov, b"trak", |trak| {
            push_full_box(trak, b"tkhd", 0, 0x0000_0003, |b| {
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&2u32.to_be_bytes()); // track_ID = 2
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&[0u8; 8]);
                b.extend_from_slice(&0u16.to_be_bytes());
                b.extend_from_slice(&1u16.to_be_bytes()); // alternate_group
                b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
                b.extend_from_slice(&0u16.to_be_bytes());
                push_identity_matrix(b);
                b.extend_from_slice(&0u32.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes());
            });
            push_box(trak, b"mdia", |mdia| {
                push_full_box(mdia, b"mdhd", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&48_000u32.to_be_bytes()); // 48kHz audio timescale
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0x55C4u16.to_be_bytes());
                    b.extend_from_slice(&0u16.to_be_bytes());
                });
                push_full_box(mdia, b"hdlr", 0, 0, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(b"soun");
                    b.extend_from_slice(&[0u8; 12]);
                    b.extend_from_slice(b"SoundHandler\0");
                });
                push_box(mdia, b"minf", |minf| {
                    push_full_box(minf, b"smhd", 0, 0, |b| {
                        b.extend_from_slice(&[0u8; 4]);
                    });
                    push_dinf(minf);
                    push_box(minf, b"stbl", |stbl| {
                        push_full_box(stbl, b"stsd", 0, 0, |stsd| {
                            stsd.extend_from_slice(&1u32.to_be_bytes());
                            push_box(stsd, b"mp4a", |entry| {
                                entry.extend_from_slice(&[0u8; 6]);
                                entry.extend_from_slice(&1u16.to_be_bytes()); // data_ref_idx
                                entry.extend_from_slice(&[0u8; 8]);
                                entry.extend_from_slice(&2u16.to_be_bytes()); // channels = 2
                                entry.extend_from_slice(&16u16.to_be_bytes()); // sampleSize = 16
                                entry.extend_from_slice(&0u16.to_be_bytes());
                                entry.extend_from_slice(&0u16.to_be_bytes());
                                entry.extend_from_slice(&(48_000u32 << 16).to_be_bytes());
                                push_full_box(entry, b"esds", 0, 0, |esds| {
                                    // ES_Descriptor (tag 0x03)
                                    esds.extend_from_slice(&[
                                        0x03, 25, 0x00, 0x02, 0x00,
                                        // DecoderConfigDescriptor (tag 0x04)
                                        0x04, 17, 0x40, 0x15, 0x00, 0x18, 0x00,
                                        0x00, 0x02, 0xEE, 0x00, // maxBitrate = 192000
                                        0x00, 0x02, 0xEE, 0x00, // avgBitrate = 192000
                                        // DecoderSpecificInfo (tag 0x05)
                                        0x05, 0x02,
                                        cfg.audio_specific_config[0],
                                        cfg.audio_specific_config[1],
                                        // SLConfigDescriptor (tag 0x06)
                                        0x06, 0x01, 0x02,
                                    ]);
                                });
                            });
                        });
                        push_dinf_and_stbl_common_tail(stbl);
                    });
                });
            });
        });

        push_box(moov, b"mvex", |mvex| {
            for track_id in [1u32, 2u32] {
                push_full_box(mvex, b"trex", 0, 0, |b| {
                    b.extend_from_slice(&track_id.to_be_bytes());
                    b.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes());
                });
            }
        });
    });

    out
}

/// Builds a crash-proof ISO BMFF media fragment (`moof` + `mdat`) for video (track 1) + AAC audio (track 2).
pub fn build_fmp4_fragment(
    seq_num: u32,
    video_base_dts_90k: u64,
    video_samples: &[VideoSample],
    audio_base_dts_48k: u64,
    audio_packets: &[Vec<u8>],
) -> Vec<u8> {
    if video_samples.is_empty() && audio_packets.is_empty() {
        return Vec::new();
    }

    let video_bytes_total: usize = video_samples.iter().map(|s| s.avcc_payload.len()).sum();
    let audio_bytes_total: usize = audio_packets.iter().map(|a| a.len()).sum();
    let mut out = Vec::with_capacity(512 + video_bytes_total + audio_bytes_total);

    let mut video_data_off_pos: Option<usize> = None;
    let mut audio_data_off_pos: Option<usize> = None;

    push_box(&mut out, b"moof", |moof| {
        push_full_box(moof, b"mfhd", 0, 0, |b| {
            b.extend_from_slice(&seq_num.to_be_bytes());
        });

        if !video_samples.is_empty() {
            push_box(moof, b"traf", |traf| {
                // default-base-is-moof (0x020000)
                push_full_box(traf, b"tfhd", 0, 0x02_0000, |b| {
                    b.extend_from_slice(&1u32.to_be_bytes()); // track_ID = 1
                });
                push_full_box(traf, b"tfdt", 1, 0, |b| {
                    b.extend_from_slice(&video_base_dts_90k.to_be_bytes());
                });
                // data_offset(0x01) + duration(0x100) + size(0x200) + flags(0x400) = 0x000701
                push_full_box(traf, b"trun", 0, 0x00_0701, |b| {
                    b.extend_from_slice(&(video_samples.len() as u32).to_be_bytes());
                    video_data_off_pos = Some(b.len());
                    b.extend_from_slice(&0i32.to_be_bytes()); // patched once moof size known
                    for s in video_samples {
                        let sample_flags: u32 = if s.is_keyframe {
                            0x0200_0000 // sample_depends_on = 2 (no other frames; sync sample)
                        } else {
                            0x0101_0000 // non-sync, depends on prior
                        };
                        b.extend_from_slice(&s.duration_90k.to_be_bytes());
                        b.extend_from_slice(&(s.avcc_payload.len() as u32).to_be_bytes());
                        b.extend_from_slice(&sample_flags.to_be_bytes());
                    }
                });
            });
        }

        if !audio_packets.is_empty() {
            push_box(moof, b"traf", |traf| {
                push_full_box(traf, b"tfhd", 0, 0x02_0000, |b| {
                    b.extend_from_slice(&2u32.to_be_bytes()); // track_ID = 2
                });
                push_full_box(traf, b"tfdt", 1, 0, |b| {
                    b.extend_from_slice(&audio_base_dts_48k.to_be_bytes());
                });
                // data_offset(0x01) + duration(0x100) + size(0x200) = 0x000301
                push_full_box(traf, b"trun", 0, 0x00_0301, |b| {
                    b.extend_from_slice(&(audio_packets.len() as u32).to_be_bytes());
                    audio_data_off_pos = Some(b.len());
                    b.extend_from_slice(&0i32.to_be_bytes()); // patched once moof size known
                    for p in audio_packets {
                        b.extend_from_slice(&1024u32.to_be_bytes());
                        b.extend_from_slice(&(p.len() as u32).to_be_bytes());
                    }
                });
            });
        }
    });

    let moof_len = out.len();
    if let Some(pos) = video_data_off_pos {
        let off = (moof_len + 8) as i32;
        out[pos..pos + 4].copy_from_slice(&off.to_be_bytes());
    }
    if let Some(pos) = audio_data_off_pos {
        let off = (moof_len + 8 + video_bytes_total) as i32;
        out[pos..pos + 4].copy_from_slice(&off.to_be_bytes());
    }

    push_box(&mut out, b"mdat", |mdat| {
        for s in video_samples {
            mdat.extend_from_slice(&s.avcc_payload);
        }
        for p in audio_packets {
            mdat.extend_from_slice(p);
        }
    });

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BitWriter {
        bytes: Vec<u8>,
        cur_byte: u8,
        bits_used: u8,
    }
    impl BitWriter {
        fn new() -> Self {
            Self { bytes: Vec::new(), cur_byte: 0, bits_used: 0 }
        }
        fn write_bit(&mut self, b: u32) {
            self.cur_byte = (self.cur_byte << 1) | ((b & 1) as u8);
            self.bits_used += 1;
            if self.bits_used == 8 {
                self.bytes.push(self.cur_byte);
                self.cur_byte = 0;
                self.bits_used = 0;
            }
        }
        fn write_ue(&mut self, v: u32) {
            let v1 = v + 1;
            let bits = 32 - v1.leading_zeros();
            for _ in 0..(bits - 1) {
                self.write_bit(0);
            }
            for i in (0..bits).rev() {
                self.write_bit((v1 >> i) & 1);
            }
        }
        fn finish(mut self) -> Vec<u8> {
            if self.bits_used > 0 {
                self.bytes.push(self.cur_byte << (8 - self.bits_used));
            }
            self.bytes
        }
    }

    #[test]
    fn parses_1080p_h264_sps_with_frame_crop() {
        // High profile 100 (1920x1088 cropped by 4 -> 1920x1080)
        let mut bw = BitWriter::new();
        bw.write_ue(0); // sps_id
        bw.write_ue(1); // chroma_format_idc = 1 (4:2:0)
        bw.write_ue(0); // bit_depth_luma_minus8
        bw.write_ue(0); // bit_depth_chroma_minus8
        bw.write_bit(0); // qpprime_y_zero_transform_bypass
        bw.write_bit(0); // seq_scaling_matrix_present_flag
        bw.write_ue(0); // log2_max_frame_num_minus4
        bw.write_ue(0); // pic_order_cnt_type
        bw.write_ue(0); // log2_max_pic_order_cnt_lsb_minus4
        bw.write_ue(1); // max_num_ref_frames
        bw.write_bit(0); // gaps
        bw.write_ue(119); // (119 + 1) * 16 = 1920
        bw.write_ue(67); // (67 + 1) * 16 = 1088
        bw.write_bit(1); // frame_mbs_only_flag
        bw.write_bit(1); // direct_8x8
        bw.write_bit(1); // frame_cropping_flag = 1
        bw.write_ue(0); // left
        bw.write_ue(0); // right
        bw.write_ue(0); // top
        bw.write_ue(4); // bottom = 4 * 2 = 8px cropped -> 1088 - 8 = 1080!

        let mut sps = vec![0x67, 100, 0x00, 42];
        sps.extend_from_slice(&bw.finish());
        assert_eq!(parse_h264_sps_dimensions(&sps), Some((1920, 1080)));
    }

    #[test]
    fn builds_valid_crash_proof_fmp4_init_and_fragments() {
        let mut annexb = Vec::new();
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xE0, 0x2A, 0x95, 0xA8, 0x1E, 0x00, 0x89, 0xF9, 0x50]);
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        annexb.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xAB, 0xCD]);

        let au = parse_access_unit(BitstreamCodec::H264, &annexb).expect("parse au");
        assert!(au.is_keyframe);
        assert!(au.sps.is_some());
        assert!(au.pps.is_some());

        let init = build_fmp4_init_segment(&Fmp4TrackConfig {
            codec: BitstreamCodec::H264,
            width: 1920,
            height: 1080,
            vps: Vec::new(),
            sps: au.sps.unwrap(),
            pps: au.pps.unwrap(),
            audio_specific_config: [0x11, 0x90],
        });
        assert_eq!(&init[4..8], b"ftyp");
        let ftyp_len = u32::from_be_bytes(init[0..4].try_into().unwrap()) as usize;
        assert_eq!(&init[ftyp_len + 4..ftyp_len + 8], b"moov");
        let moov_len = u32::from_be_bytes(init[ftyp_len..ftyp_len + 4].try_into().unwrap()) as usize;
        assert_eq!(ftyp_len + moov_len, init.len());

        let vs = VideoSample {
            avcc_payload: vec![0, 0, 0, 6, 0x65, 0x88, 0x11, 0x22, 0x33, 0x44],
            duration_90k: 1500,
            is_keyframe: true,
        };
        let apkt = vec![0x21u8, 0x10, 0x05, 0xAA, 0xBB];
        let frag = build_fmp4_fragment(1, 0, &[vs], 0, &[apkt]);
        let moof_len = u32::from_be_bytes(frag[0..4].try_into().unwrap()) as usize;
        assert_eq!(&frag[4..8], b"moof");
        assert_eq!(&frag[moof_len + 4..moof_len + 8], b"mdat");

        // Verify moof-relative video/audio data_offset markers land cleanly on payload inside mdat
        assert_eq!(&frag[moof_len + 8..moof_len + 12], &[0, 0, 0, 6]);
        assert_eq!(&frag[moof_len + 18..moof_len + 23], &[0x21, 0x10, 0x05, 0xAA, 0xBB]);
    }
}
