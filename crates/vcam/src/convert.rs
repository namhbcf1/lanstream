use crate::dshow::{
    GUID, MEDIASUBTYPE_MJPG, MEDIASUBTYPE_NV12, MEDIASUBTYPE_RGB32, MEDIASUBTYPE_YUY2,
};
use std::io::Cursor;
use std::ptr::copy_nonoverlapping;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Nv12,
    Yuy2,
    Mjpg,
    Rgb32,
}

impl PixelFormat {
    pub fn from_subtype(st: &GUID) -> Option<Self> {
        if *st == MEDIASUBTYPE_NV12 {
            Some(Self::Nv12)
        } else if *st == MEDIASUBTYPE_YUY2 {
            Some(Self::Yuy2)
        } else if *st == MEDIASUBTYPE_MJPG {
            Some(Self::Mjpg)
        } else if *st == MEDIASUBTYPE_RGB32 {
            Some(Self::Rgb32)
        } else {
            None
        }
    }

    pub fn to_subtype(self) -> GUID {
        match self {
            Self::Nv12 => MEDIASUBTYPE_NV12,
            Self::Yuy2 => MEDIASUBTYPE_YUY2,
            Self::Mjpg => MEDIASUBTYPE_MJPG,
            Self::Rgb32 => MEDIASUBTYPE_RGB32,
        }
    }

    pub fn frame_bytes(self, w: u32, h: u32) -> usize {
        let wu = w as usize;
        let hu = h as usize;
        match self {
            Self::Nv12 => (wu * hu * 3) / 2,
            Self::Yuy2 | Self::Mjpg => wu * hu * 2,
            Self::Rgb32 => wu * hu * 4,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VideoOutFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pix: PixelFormat,
    pub bottom_up_rgb: bool,
}

impl VideoOutFormat {
    pub fn default_1080p60() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            pix: PixelFormat::Nv12,
            bottom_up_rgb: false,
        }
    }

    pub fn interval_100ns(&self) -> i64 {
        10_000_000i64 / (self.fps.clamp(10, 240) as i64)
    }

    pub fn byte_len(&self) -> usize {
        self.pix.frame_bytes(self.width, self.height)
    }
}

/// Converts/resizes planar `NV12` (`src_w x src_h`) into the negotiated DirectShow format.
/// Returns actual byte count written to `dst` (`<= dst.len()`).
pub fn write_nv12_into_output(
    src_nv12: &[u8],
    src_w: u32,
    src_h: u32,
    fmt: &VideoOutFormat,
    dst: &mut [u8],
    ycbcr_scratch: &mut Vec<u8>,
) -> usize {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = fmt.width as usize;
    let dh = fmt.height as usize;
    let src_needed = (sw * sh * 3) / 2;
    let dst_needed = fmt.byte_len();
    if src_nv12.len() < src_needed || dst.len() < dst_needed || sw < 2 || sh < 2 || dw < 2 || dh < 2 {
        return 0;
    }

    let src_y = &src_nv12[..sw * sh];
    let src_uv = &src_nv12[sw * sh..src_needed];

    match fmt.pix {
        PixelFormat::Nv12 => {
            if sw == dw && sh == dh {
                unsafe {
                    copy_nonoverlapping(src_nv12.as_ptr(), dst.as_mut_ptr(), dst_needed);
                }
                return dst_needed;
            }
            let (dst_y, dst_uv) = dst[..dst_needed].split_at_mut(dw * dh);
            for dy in 0..dh {
                let sy = (dy * sh) / dh;
                let srow = &src_y[sy * sw..sy * sw + sw];
                let drow = &mut dst_y[dy * dw..dy * dw + dw];
                for dx in 0..dw {
                    let sx = (dx * sw) / dw;
                    drow[dx] = srow[sx];
                }
            }
            let dh2 = dh / 2;
            let sh2 = sh / 2;
            let sw2 = sw / 2;
            let dw2 = dw / 2;
            for dy in 0..dh2 {
                let sy = (dy * sh2) / dh2;
                let srow = &src_uv[sy * sw..sy * sw + sw];
                let drow = &mut dst_uv[dy * dw..dy * dw + dw];
                for dx_pair in 0..dw2 {
                    let sx_pair = ((dx_pair * sw2) / dw2) * 2;
                    drow[dx_pair * 2] = srow[sx_pair];
                    drow[dx_pair * 2 + 1] = srow[sx_pair + 1];
                }
            }
            dst_needed
        }
        PixelFormat::Yuy2 => {
            if sw == dw && sh == dh {
                for y in 0..dh {
                    let y_row = &src_y[y * sw..(y + 1) * sw];
                    let uv_row = &src_uv[(y / 2) * sw..((y / 2) + 1) * sw];
                    let d_row = &mut dst[y * dw * 2..(y + 1) * dw * 2];
                    for ((yp, uvp), out) in y_row
                        .chunks_exact(2)
                        .zip(uv_row.chunks_exact(2))
                        .zip(d_row.chunks_exact_mut(4))
                    {
                        out[0] = yp[0];
                        out[1] = uvp[0];
                        out[2] = yp[1];
                        out[3] = uvp[1];
                    }
                }
                return dst_needed;
            }
            let dw2 = dw / 2;
            let sw2 = sw / 2;
            for dy in 0..dh {
                let sy = (dy * sh) / dh;
                let suv_y = (sy / 2) * sw;
                let sy_row = sy * sw;
                let drow = &mut dst[dy * dw * 2..(dy + 1) * dw * 2];
                for pair in 0..dw2 {
                    let dx0 = pair * 2;
                    let sx0 = (dx0 * sw) / dw;
                    let sx1 = ((dx0 + 1) * sw) / dw;
                    let uv_idx = suv_y + ((pair * sw2) / dw2) * 2;
                    let out_off = pair * 4;
                    drow[out_off] = src_y[sy_row + sx0];
                    drow[out_off + 1] = src_uv[uv_idx];
                    drow[out_off + 2] = src_y[sy_row + sx1];
                    drow[out_off + 3] = src_uv[uv_idx + 1];
                }
            }
            dst_needed
        }
        PixelFormat::Mjpg => {
            let ycbcr_len = dw * dh * 3;
            if ycbcr_scratch.len() != ycbcr_len {
                ycbcr_scratch.resize(ycbcr_len, 0);
            }
            if sw == dw && sh == dh {
                for y in 0..dh {
                    let y_row = &src_y[y * sw..(y + 1) * sw];
                    let uv_row = &src_uv[(y / 2) * sw..((y / 2) + 1) * sw];
                    let d_row = &mut ycbcr_scratch[y * dw * 3..(y + 1) * dw * 3];
                    for ((yp, uvp), out) in y_row
                        .chunks_exact(2)
                        .zip(uv_row.chunks_exact(2))
                        .zip(d_row.chunks_exact_mut(6))
                    {
                        let u = uvp[0];
                        let v = uvp[1];
                        out[0] = yp[0];
                        out[1] = u;
                        out[2] = v;
                        out[3] = yp[1];
                        out[4] = u;
                        out[5] = v;
                    }
                }
            } else {
                for dy in 0..dh {
                    let sy = (dy * sh) / dh;
                    let suv_y = (sy / 2) * sw;
                    let sy_row = sy * sw;
                    let drow = &mut ycbcr_scratch[dy * dw * 3..(dy + 1) * dw * 3];
                    for dx in 0..dw {
                        let sx = (dx * sw) / dw;
                        let uv_idx = suv_y + (sx & !1);
                        let o = dx * 3;
                        drow[o] = src_y[sy_row + sx];
                        drow[o + 1] = src_uv[uv_idx];
                        drow[o + 2] = src_uv[uv_idx + 1];
                    }
                }
            }
            let mut cursor = Cursor::new(&mut dst[..]);
            let mut encoder = jpeg_encoder::Encoder::new(&mut cursor, 88);
            encoder.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
            if encoder
                .encode(
                    &ycbcr_scratch[..ycbcr_len],
                    dw as u16,
                    dh as u16,
                    jpeg_encoder::ColorType::Ycbcr,
                )
                .is_ok()
            {
                cursor.position() as usize
            } else {
                0
            }
        }
        PixelFormat::Rgb32 => {
            if sw == dw && sh == dh {
                for dy in 0..dh {
                    let out_y = if fmt.bottom_up_rgb { dh - 1 - dy } else { dy };
                    let y_row = &src_y[dy * sw..(dy + 1) * sw];
                    let uv_row = &src_uv[(dy / 2) * sw..((dy / 2) + 1) * sw];
                    let drow = &mut dst[out_y * dw * 4..(out_y + 1) * dw * 4];
                    for ((yp, uvp), out) in y_row
                        .chunks_exact(2)
                        .zip(uv_row.chunks_exact(2))
                        .zip(drow.chunks_exact_mut(8))
                    {
                        let u = uvp[0] as i32 - 128;
                        let v = uvp[1] as i32 - 128;
                        let c0 = (yp[0] as i32 - 16).max(0) * 298;
                        let c1 = (yp[1] as i32 - 16).max(0) * 298;
                        out[0] = ((c0 + 541 * u + 128) >> 8).clamp(0, 255) as u8;
                        out[1] = ((c0 - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
                        out[2] = ((c0 + 459 * v + 128) >> 8).clamp(0, 255) as u8;
                        out[3] = 255;
                        out[4] = ((c1 + 541 * u + 128) >> 8).clamp(0, 255) as u8;
                        out[5] = ((c1 - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
                        out[6] = ((c1 + 459 * v + 128) >> 8).clamp(0, 255) as u8;
                        out[7] = 255;
                    }
                }
                return dst_needed;
            }
            for dy in 0..dh {
                let sy = (dy * sh) / dh;
                let out_y = if fmt.bottom_up_rgb { dh - 1 - dy } else { dy };
                let suv_y = (sy / 2) * sw;
                let sy_row = sy * sw;
                let drow = &mut dst[out_y * dw * 4..(out_y + 1) * dw * 4];
                for dx in 0..dw {
                    let sx = (dx * sw) / dw;
                    let yv = src_y[sy_row + sx] as i32;
                    let uv_idx = suv_y + (sx & !1);
                    let u = src_uv[uv_idx] as i32 - 128;
                    let v = src_uv[uv_idx + 1] as i32 - 128;

                    // BT.709 limited/studio YUV -> BGRA (`RGB32` in Windows DIB is B,G,R,0xFF)
                    let c = (yv - 16).max(0) * 298;
                    let r = ((c + 459 * v + 128) >> 8).clamp(0, 255) as u8;
                    let g = ((c - 55 * u - 136 * v + 128) >> 8).clamp(0, 255) as u8;
                    let b = ((c + 541 * u + 128) >> 8).clamp(0, 255) as u8;

                    let o = dx * 4;
                    drow[o] = b;
                    drow[o + 1] = g;
                    drow[o + 2] = r;
                    drow[o + 3] = 255;
                }
            }
            dst_needed
        }
    }
}

fn glyph_5x7(ch: u8) -> [u8; 7] {
    match ch {
        b'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        b'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        b'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        b'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        b'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        b'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        b'M' => [0x11, 0x1B, 0x15, 0x11, 0x11, 0x11, 0x11],
        b'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        b'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        b'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        b'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        b'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        b'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        b'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        b'-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        _ => [0; 7],
    }
}

/// Builds a crisp 640x360 dark-graphite NV12 standby frame `"LANSTREAM CAPTURE CARD - STANDBY"`.
pub fn build_standby_nv12_640x360() -> Vec<u8> {
    let w = 640usize;
    let h = 360usize;
    let mut buf = vec![0u8; (w * h * 3) / 2];
    let (y_plane, uv_plane) = buf.split_at_mut(w * h);
    y_plane.fill(24);
    uv_plane.fill(128);

    // Subtle steel-blue hairline accent bar near center (`#589DF6` luma ~ 146, U ~ 196, V ~ 104)
    for y in 154..156 {
        for x in 140..500 {
            y_plane[y * w + x] = 146;
            uv_plane[(y / 2) * w + (x & !1)] = 196;
            uv_plane[(y / 2) * w + (x & !1) + 1] = 104;
        }
    }

    let text = b"LANSTREAM CAPTURE CARD - STANDBY";
    let scale = 2usize;
    let char_adv = 6 * scale;
    let total_w = text.len() * char_adv;
    let start_x = (w - total_w) / 2;
    let start_y = 174usize;

    for (idx, &ch) in text.iter().enumerate() {
        let rows = glyph_5x7(ch);
        let cx = start_x + idx * char_adv;
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5usize {
                if ((bits >> (4 - rx)) & 1) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            let py = start_y + ry * scale + sy;
                            if px < w && py < h {
                                y_plane[py * w + px] = 218;
                            }
                        }
                    }
                }
            }
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_nv12_to_yuy2_and_rgb32_top_and_bottom_up() {
        let nv12 = vec![
            16, 16, 16, 16, // Y
            128, 128, // UV (neutral black)
        ];
        // Wait: 2x2 NV12 requires 4 Y + 2 UV = 6 bytes.
        let fmt_yuy2 = VideoOutFormat {
            width: 2,
            height: 2,
            fps: 60,
            pix: PixelFormat::Yuy2,
            bottom_up_rgb: false,
        };
        let mut scratch = Vec::new();
        let mut out_yuy2 = vec![0u8; fmt_yuy2.byte_len()];
        let w_yuy2 = write_nv12_into_output(&nv12, 2, 2, &fmt_yuy2, &mut out_yuy2, &mut scratch);
        assert_eq!(w_yuy2, out_yuy2.len());
        assert_eq!(out_yuy2, vec![16, 128, 16, 128, 16, 128, 16, 128]);

        // Test MJPG encoding produces valid JPEG SOI (FF D8) .. EOI (FF D9) markers!
        let fmt_mjpg = VideoOutFormat {
            width: 64,
            height: 64,
            fps: 60,
            pix: PixelFormat::Mjpg,
            bottom_up_rgb: false,
        };
        let nv12_64x64 = vec![128u8; (64 * 64 * 3) / 2];
        let mut out_mjpg = vec![0u8; fmt_mjpg.byte_len()];
        let w_mjpg = write_nv12_into_output(&nv12_64x64, 64, 64, &fmt_mjpg, &mut out_mjpg, &mut scratch);
        assert!(w_mjpg > 20 && w_mjpg <= out_mjpg.len());
        assert_eq!(&out_mjpg[0..2], &[0xFF, 0xD8]);
        assert_eq!(&out_mjpg[w_mjpg - 2..w_mjpg], &[0xFF, 0xD9]);

        // White bottom row, black top row in 2x2 NV12 -> check bottom-up RGB32 flips rows!
        let split_nv12 = vec![
            16, 16, // top row Y = black
            235, 235, // bottom row Y = white
            128, 128,
        ];
        let fmt_bu = VideoOutFormat {
            width: 2,
            height: 2,
            fps: 60,
            pix: PixelFormat::Rgb32,
            bottom_up_rgb: true,
        };
        let mut out_rgb = vec![0u8; fmt_bu.byte_len()];
        let w_rgb = write_nv12_into_output(&split_nv12, 2, 2, &fmt_bu, &mut out_rgb, &mut scratch);
        assert_eq!(w_rgb, out_rgb.len());
        // Bottom-up: buffer row 0 is image bottom row (white ~ 255)
        assert!(out_rgb[0] >= 250 && out_rgb[1] >= 250 && out_rgb[2] >= 250 && out_rgb[3] == 255);
        // Buffer row 1 is image top row (black ~ 0)
        assert!(out_rgb[8] <= 4 && out_rgb[9] <= 4 && out_rgb[10] <= 4 && out_rgb[11] == 255);
    }

    #[test]
    fn standby_frame_has_exact_nv12_size() {
        let buf = build_standby_nv12_640x360();
        assert_eq!(buf.len(), (640 * 360 * 3) / 2);
    }

    #[test]
    fn fast_yuy2_1to1_matches_pattern_exactly() {
        let w = 8u32;
        let h = 4u32;
        let mut nv12 = Vec::with_capacity((w * h * 3 / 2) as usize);
        for i in 0..(w * h) {
            nv12.push(((i * 7 + 16) % 240) as u8);
        }
        for i in 0..(w * h / 2) {
            nv12.push(((i * 11 + 64) % 240) as u8);
        }
        let fmt = VideoOutFormat {
            width: w,
            height: h,
            fps: 60,
            pix: PixelFormat::Yuy2,
            bottom_up_rgb: false,
        };
        let mut scratch = Vec::new();
        let mut out = vec![0u8; fmt.byte_len()];
        let n = write_nv12_into_output(&nv12, w, h, &fmt, &mut out, &mut scratch);
        assert_eq!(n, out.len());

        let wu = w as usize;
        let y_plane = &nv12[..wu * (h as usize)];
        let uv_plane = &nv12[wu * (h as usize)..];
        for r in 0..(h as usize) {
            for p in 0..(wu / 2) {
                let off = (r * wu + p * 2) * 2;
                assert_eq!(out[off], y_plane[r * wu + p * 2]);
                assert_eq!(out[off + 1], uv_plane[(r / 2) * wu + p * 2]);
                assert_eq!(out[off + 2], y_plane[r * wu + p * 2 + 1]);
                assert_eq!(out[off + 3], uv_plane[(r / 2) * wu + p * 2 + 1]);
            }
        }
    }
}
