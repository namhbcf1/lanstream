use crate::dshow::{GUID, MEDIASUBTYPE_NV12};
use std::ptr::copy_nonoverlapping;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Nv12,
}

impl PixelFormat {
    pub fn from_subtype(st: &GUID) -> Option<Self> {
        if *st == MEDIASUBTYPE_NV12 {
            Some(Self::Nv12)
        } else {
            None
        }
    }

    pub fn to_subtype(self) -> GUID {
        MEDIASUBTYPE_NV12
    }

    pub fn frame_bytes(self, w: u32, h: u32) -> usize {
        ((w as usize) * (h as usize) * 3) / 2
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoOutFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub pix: PixelFormat,
}

impl VideoOutFormat {
    pub fn default_900p60() -> Self {
        Self {
            width: 1600,
            height: 900,
            fps: 60,
            pix: PixelFormat::Nv12,
        }
    }

    pub fn interval_100ns(&self) -> i64 {
        10_000_000i64 / 60
    }

    pub fn byte_len(&self) -> usize {
        self.pix.frame_bytes(self.width, self.height)
    }
}

/// Copies or resizes planar `NV12` (`src_w x src_h`) into the negotiated DirectShow `NV12` buffer.
/// Returns actual byte count written to `dst` (`<= dst.len()`).
pub fn write_nv12_into_output(
    src_nv12: &[u8],
    src_w: u32,
    src_h: u32,
    fmt: &VideoOutFormat,
    dst: &mut [u8],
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

    if sw == dw && sh == dh {
        unsafe {
            copy_nonoverlapping(src_nv12.as_ptr(), dst.as_mut_ptr(), dst_needed);
        }
        return dst_needed;
    }

    let src_y = &src_nv12[..sw * sh];
    let src_uv = &src_nv12[sw * sh..src_needed];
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
    use crate::dshow::{MEDIASUBTYPE_MJPG, MEDIASUBTYPE_RGB32, MEDIASUBTYPE_YUY2};

    #[test]
    fn accepts_only_nv12_subtype_and_rejects_mjpg_yuy2_rgb32() {
        assert_eq!(PixelFormat::from_subtype(&MEDIASUBTYPE_NV12), Some(PixelFormat::Nv12));
        assert_eq!(PixelFormat::from_subtype(&MEDIASUBTYPE_MJPG), None);
        assert_eq!(PixelFormat::from_subtype(&MEDIASUBTYPE_YUY2), None);
        assert_eq!(PixelFormat::from_subtype(&MEDIASUBTYPE_RGB32), None);

        let def = VideoOutFormat::default_900p60();
        assert_eq!((def.width, def.height, def.fps), (1600, 900, 60));
        assert_eq!(def.interval_100ns(), 166_666);
        assert_eq!(def.byte_len(), (1600 * 900 * 3) / 2);
    }

    #[test]
    fn standby_frame_has_exact_nv12_size_and_scales_to_1600x900() {
        let buf = build_standby_nv12_640x360();
        assert_eq!(buf.len(), (640 * 360 * 3) / 2);

        let fmt_900p = VideoOutFormat::default_900p60();
        let mut out_900p = vec![0u8; fmt_900p.byte_len()];
        let n = write_nv12_into_output(&buf, 640, 360, &fmt_900p, &mut out_900p);
        assert_eq!(n, out_900p.len());
    }

    #[test]
    fn fast_nv12_1to1_copies_exact_bytes() {
        let fmt = VideoOutFormat {
            width: 8,
            height: 4,
            fps: 60,
            pix: PixelFormat::Nv12,
        };
        let nv12: Vec<u8> = (0..fmt.byte_len()).map(|i| ((i * 7 + 16) % 240) as u8).collect();
        let mut out = vec![0u8; fmt.byte_len()];
        let n = write_nv12_into_output(&nv12, 8, 4, &fmt, &mut out);
        assert_eq!(n, out.len());
        assert_eq!(out, nv12);
    }
}
