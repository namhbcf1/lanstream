use super::ShmVideoWriter;
use std::sync::atomic::AtomicI32;
pub static D3D: AtomicI32 = AtomicI32::new(-1);

#[derive(Default)]
pub struct Scaler {
    pixels: Vec<u8>,
    previous: Vec<u8>,
    motion: u32,
    cooldown: u32,
}

extern "C" {
    fn ultra_gpu(
        texture: *mut u8,
        slice: usize,
        user: *mut std::ffi::c_void,
        publish: unsafe extern "C" fn(*mut std::ffi::c_void, *const u8, u32) -> i32,
    ) -> i32;
}
struct Context<'a>(&'a mut Scaler, &'a ShmVideoWriter);
unsafe extern "C" fn publish(ptr: *mut std::ffi::c_void, y: *const u8, stride: u32) -> i32 {
    if y.is_null() || stride < 1920 {
        return 0;
    }
    let ctx = &mut *ptr.cast::<Context>();
    ctx.0
        .measure(ctx.1, 2560, true, y, stride as usize, 1920, 1080);
    ctx.1.write_nv12_planes(
        1920,
        1080,
        60,
        y,
        stride as usize,
        y.add(stride as usize * 1080),
        stride as usize,
    ) as i32
}

// Exact separable area filter for 4:3 reduction. Interleaved UV is filtered per channel.
unsafe fn shrink<const C: usize>(src: *const u8, stride: usize, dst: &mut [u8]) {
    for (row, out) in dst.chunks_exact_mut(1920).enumerate() {
        let a = src.add(row * 4 / 3 * stride);
        let b = a.add(stride);
        let wy = (row % 3 + 1) as u32;
        for (group, block) in out.chunks_exact_mut(3 * C).enumerate() {
            for x in 0..3 {
                let wx = x as u32 + 1;
                for c in 0..C {
                    let i = (group * 4 + x) * C + c;
                    let top = *a.add(i) as u32 * (4 - wx) + *a.add(i + C) as u32 * wx;
                    let bot = *b.add(i) as u32 * (4 - wx) + *b.add(i + C) as u32 * wx;
                    block[x * C + c] = ((top * (4 - wy) + bot * wy + 8) >> 4) as u8;
                }
            }
        }
    }
}
impl Scaler {
    pub unsafe fn gpu(&mut self, writer: &ShmVideoWriter, tex: *mut u8, slice: usize) -> bool {
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return false;
        }
        let mut ctx = Context(self, writer);
        let status = ultra_gpu(tex, slice, (&mut ctx as *mut Context).cast(), publish);
        let ok = status > 0;
        if !ok {
            static LOGGED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                lanstream_shm::append_diag_event(
                    "lanstream_tap",
                    "INFO",
                    "ScalingFallback",
                    &format!("Using CPU area filter (D3D11 status {status})"),
                    "{}",
                );
            }
            self.cooldown = 300;
        }
        ok
    }
    unsafe fn measure(
        &mut self,
        writer: &ShmVideoWriter,
        source: u32,
        gpu: bool,
        y: *const u8,
        stride: usize,
        w: usize,
        h: usize,
    ) {
        let mut change = 0u32;
        self.previous.resize(64 * 36, 0);
        for (i, v) in self.previous.iter_mut().enumerate() {
            let sample = *y.add((i / 64 * h / 36) * stride + i % 64 * w / 64);
            change += sample.abs_diff(*v) as u32;
            *v = sample;
        }
        self.motion = (7 * self.motion + change / (64 * 36) + 4) / 8;
        writer.set_source(source, self.motion, gpu);
    }
    pub unsafe fn submit(
        &mut self,
        writer: &ShmVideoWriter,
        w: u32,
        h: u32,
        fps: u32,
        y: *const u8,
        ys: usize,
        uv: *const u8,
        us: usize,
    ) -> bool {
        if y.is_null() || uv.is_null() || ys < w as usize || us < w as usize {
            return false;
        }
        self.measure(writer, w, false, y, ys, w as usize, h as usize);
        if (w, h) != (2560, 1440) {
            return writer.write_nv12_planes(w, h, fps, y, ys, uv, us);
        }
        let size = 1920 * 1080;
        self.pixels.resize(size * 3 / 2, 0);
        let (luma, chroma) = self.pixels.split_at_mut(size);
        shrink::<1>(y, ys, luma);
        shrink::<2>(uv, us, chroma);
        writer.write_nv12_planes(1920, 1080, fps, luma.as_ptr(), 1920, chroma.as_ptr(), 1920)
    }
}
#[test]
fn area_preserves_chroma_and_stride() {
    let mut input = vec![0; 2576 * 4];
    for row in input.chunks_mut(2576) {
        for pair in row[..2560].chunks_mut(2) {
            pair.copy_from_slice(&[37, 193]);
        }
    }
    let mut result = vec![0; 1920 * 3];
    unsafe {
        shrink::<2>(input.as_ptr(), 2576, &mut result);
    }
    assert!(result.chunks(2).all(|v| v == [37, 193]));
    for row in input.chunks_mut(2576) {
        row[..4].copy_from_slice(&[0, 40, 80, 120]);
    }
    unsafe {
        shrink::<1>(input.as_ptr(), 2576, &mut result);
    }
    assert_eq!(&result[..3], &[10, 60, 110]);
}
