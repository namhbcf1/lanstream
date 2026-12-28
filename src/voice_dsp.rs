//! Voice-only DSP chain for the webcam microphone on the sender (Máy 1).
//!
//! ```text
//! HPF (85 Hz) -> RNNoise (nnnoiseless 0.5) -> smoothed VAD + debounce/hold
//!   (+ pitch-strength check) -> impulse guard -> voice gate (fast attack /
//!   slow release, floor gain) -> gain -> soft-knee compressor with gate-aware
//!   makeup -> limiter / soft clip
//! ```
//!
//! 48 kHz mono, fixed 480-sample frames (10 ms). Adapted from the user's
//! TP Audio Router (`dsp.rs`) and trimmed to a single "auto voice-only"
//! configuration: RNNoise on, VAD gate on, gate floor -42 dB. White noise at
//! -19 dBFS is loud enough to push RNNoise's own VAD to ~0.8, so the gate also
//! requires periodic voiced content in the human pitch range before it opens.
//! Every output sample is finite and clamped to [-1, 1].

use std::f64::consts::TAU;

pub const VOICE_SR: u32 = 48_000;
pub const VOICE_FRAME: usize = 480;

/// Tunables for the chain. `Default` is the "auto voice-only" configuration
/// (RNNoise on, VAD gate on, auto gate floor) and is what the app should use.
#[derive(Clone, Debug)]
pub struct VoiceDspParams {
    /// RNNoise + VAD voice gate ("chỉ giọng nói"). When false only HPF, gain,
    /// compressor and limiter run (gate always open).
    pub voice_only: bool,
    /// RNNoise speech probability (0..1) above which a frame counts as voice.
    pub vad_threshold: f32,
    /// Consecutive raw VAD hits required before the voice gate opens.
    pub vad_debounce_frames: u32,
    /// Hangover (frames, 10 ms each) keeping the gate open after speech stops.
    pub vad_hold_frames: usize,
    /// Minimum RMS of the denoised frame to count as speech (rejects blips).
    pub voice_rms_min: f32,
    /// Minimum pitch strength (normalized autocorrelation peak in the 50–520 Hz
    /// pitch range) for a frame to count as voiced. White noise, fans, claps
    /// and keyboard clicks stay below this; voiced speech scores 0.7–1.0.
    pub min_harmonicity: f32,
    /// Linear gain while the gate is closed (-42 dB by default).
    pub gate_floor: f32,
    /// High-pass cutoff in Hz (default 85 Hz).
    pub hpf_hz: f32,
    /// Static gain applied before the compressor (dB).
    pub gain_db: f32,
    /// Soft-knee compressor threshold (dBFS) and ratio.
    pub comp_threshold_db: f32,
    pub comp_ratio: f32,
    /// Extra makeup gain (dB) applied only while the voice gate is open.
    pub makeup_db: f32,
    /// Limiter ceiling (linear, 0.944 = -0.5 dBFS).
    pub limiter_threshold: f32,
}

impl Default for VoiceDspParams {
    fn default() -> Self {
        Self {
            voice_only: true,
            vad_threshold: 0.35,
            vad_debounce_frames: 2,
            vad_hold_frames: 18,
            voice_rms_min: 0.006,
            min_harmonicity: 0.5,
            gate_floor: 0.008,
            hpf_hz: 85.0,
            gain_db: 8.0,
            comp_threshold_db: -22.0,
            comp_ratio: 4.0,
            makeup_db: 6.0,
            limiter_threshold: 0.944,
        }
    }
}

/// Per-frame telemetry returned by [`VoiceChain::process_mono_frame`].
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTelemetry {
    /// Smoothed RNNoise speech probability (0..1; 0 when `voice_only` is off).
    pub vad: f32,
    /// True while the voice gate is open (speech detected or in hangover).
    pub gate_open: bool,
    /// Peak |output| of the processed frame (always in 0..=1).
    pub peak: f32,
}

#[inline]
fn sanitize(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

#[inline]
fn flush_f64(x: f64) -> f64 {
    if x.is_finite() && x.abs() >= 1e-20 {
        x
    } else {
        0.0
    }
}

fn frame_rms(frame: &[f32; VOICE_FRAME]) -> f32 {
    let mut sq = 0.0f32;
    for &s in frame.iter() {
        sq += s * s;
    }
    (sq / VOICE_FRAME as f32).sqrt()
}

fn frame_peak(frame: &[f32; VOICE_FRAME]) -> f32 {
    let mut peak = 0.0f32;
    for &s in frame.iter() {
        peak = peak.max(s.abs());
    }
    if peak.is_finite() {
        peak
    } else {
        0.0
    }
}

/// 2nd-order Butterworth high-pass (transposed direct form II).
#[derive(Clone, Copy, Debug)]
struct HighPass {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl HighPass {
    fn new(fs: f64, freq: f64, q: f64) -> Self {
        let w0 = TAU * freq / fs;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: -(1.0 + cos_w0) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn step(&mut self, x: f32) -> f32 {
        let x = if x.is_finite() {
            f64::from(x.clamp(-1.0, 1.0))
        } else {
            0.0
        };
        let z1 = flush_f64(self.z1);
        let z2 = flush_f64(self.z2);
        let y = flush_f64(self.b0 * x + z1);
        self.z1 = flush_f64(self.b1 * x - self.a1 * y + z2);
        self.z2 = flush_f64(self.b2 * x - self.a2 * y);
        y as f32
    }
}

const PITCH_N: usize = 120;
const PITCH_HIST: usize = 240;

/// Pitch-strength tracker used to tell voiced speech from noise.
///
/// RNNoise's own VAD is fooled by loud broadband noise, so a voicing check is
/// added: three consecutive 10 ms frames are decimated to 12 kHz (120 samples
/// each) and the normalized autocorrelation is evaluated over a fixed
/// 120-sample window, `x[240-lag .. 360-lag)` vs `x[240..360)`, for lags
/// 23..=240 (50–520 Hz). Only local maxima of the correlation count, so
/// monotonically decaying low-passed noise (fans) does not score high.
struct PitchTracker {
    hist: [f32; PITCH_HIST],
}

impl PitchTracker {
    fn new() -> Self {
        Self {
            hist: [0.0; PITCH_HIST],
        }
    }

    #[inline]
    fn decimate(frame: &[f32; VOICE_FRAME]) -> [f32; PITCH_N] {
        let mut cur = [0.0f32; PITCH_N];
        for (i, c) in cur.iter_mut().enumerate() {
            let b = i * 4;
            *c = 0.25 * (frame[b] + frame[b + 1] + frame[b + 2] + frame[b + 3]);
        }
        cur
    }

    /// Push one 48 kHz frame and return the pitch strength of the latest frame
    /// (0..1; highest local autocorrelation peak in the pitch lag range).
    fn push_frame(&mut self, frame: &[f32; VOICE_FRAME]) -> f32 {
        let cur = Self::decimate(frame);
        let mut x = [0.0f32; PITCH_HIST + PITCH_N];
        x[..PITCH_HIST].copy_from_slice(&self.hist);
        x[PITCH_HIST..].copy_from_slice(&cur);
        self.hist.copy_within(PITCH_N..PITCH_HIST, 0);
        self.hist[PITCH_HIST - PITCH_N..].copy_from_slice(&cur);

        let mut e_b = 0.0f32;
        for &v in &x[PITCH_HIST..] {
            e_b += v * v;
        }
        if !e_b.is_finite() || e_b <= 1e-9 {
            return 0.0;
        }
        let mut r = [0.0f32; 241];
        for lag in 23..=240usize {
            let a0 = PITCH_HIST - lag;
            let mut num = 0.0f32;
            let mut e_a = 0.0f32;
            for n in 0..PITCH_N {
                let a = x[a0 + n];
                let b = x[PITCH_HIST + n];
                num += a * b;
                e_a += a * a;
            }
            let den = (e_a * e_b).sqrt();
            r[lag] = if den > 1e-12 { num / den } else { 0.0 };
        }
        let mut best = 0.0f32;
        for lag in 24..=239usize {
            if r[lag] > r[lag - 1] && r[lag] >= r[lag + 1] {
                best = best.max(r[lag]);
            }
        }
        if best.is_finite() {
            best.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Stateful 48 kHz mono voice-only chain. One instance per microphone stream.
pub struct VoiceChain {
    params: VoiceDspParams,
    hpf: HighPass,
    /// RNNoise denoiser (pure Rust, 48 kHz 480-sample frames). Created lazily once.
    rnnoise: Option<Box<nnnoiseless::DenoiseState<'static>>>,
    /// First RNNoise output frame is a fade-in artefact: keep the dry frame for it.
    rnnoise_started: bool,
    /// Smoothed RNNoise voice-activity probability.
    vad: f32,
    /// Pitch strength of the latest denoised frame (voiced-speech evidence).
    pitch: PitchTracker,
    /// Consecutive frames where the raw VAD was above the threshold (debounce).
    vad_hits: u32,
    /// Hangover frames remaining while the voice gate is open.
    voice_hold: usize,
    gate_open: bool,
    gate_gain: f32,
    /// Impulse (clap / chair scrape) suppressor gain.
    impulse_gain: f32,
    gain_lin_cur: f32,
    comp_env_db: f32,
    lim_gain: f32,
}

impl VoiceChain {
    pub fn new(params: VoiceDspParams) -> Self {
        let mut p = params;
        p.vad_threshold = finite_or(p.vad_threshold, 0.35).clamp(0.0, 1.0);
        p.vad_debounce_frames = p.vad_debounce_frames.min(50);
        p.vad_hold_frames = p.vad_hold_frames.min(200);
        p.voice_rms_min = finite_or(p.voice_rms_min, 0.006).max(0.0);
        p.min_harmonicity = finite_or(p.min_harmonicity, 0.5).clamp(0.0, 1.0);
        p.gate_floor = finite_or(p.gate_floor, 0.008).clamp(0.0, 1.0);
        p.hpf_hz = finite_or(p.hpf_hz, 85.0).clamp(20.0, 400.0);
        p.gain_db = finite_or(p.gain_db, 8.0).clamp(-12.0, 20.0);
        p.comp_threshold_db = finite_or(p.comp_threshold_db, -22.0).clamp(-60.0, 0.0);
        p.comp_ratio = finite_or(p.comp_ratio, 4.0).clamp(1.0, 20.0);
        p.makeup_db = finite_or(p.makeup_db, 6.0).clamp(0.0, 20.0);
        p.limiter_threshold = finite_or(p.limiter_threshold, 0.944).clamp(0.1, 0.999);
        let hpf = HighPass::new(
            f64::from(VOICE_SR),
            f64::from(p.hpf_hz),
            std::f64::consts::FRAC_1_SQRT_2,
        );
        Self {
            gate_open: !p.voice_only,
            gate_gain: if p.voice_only { p.gate_floor } else { 1.0 },
            gain_lin_cur: 10f32.powf(p.gain_db / 20.0),
            params: p,
            hpf,
            rnnoise: None,
            rnnoise_started: false,
            vad: 0.0,
            pitch: PitchTracker::new(),
            vad_hits: 0,
            voice_hold: 0,
            impulse_gain: 1.0,
            comp_env_db: -60.0,
            lim_gain: 1.0,
        }
    }

    /// Processes exactly 480 mono samples in place (48 kHz). Returns telemetry.
    pub fn process_mono_frame(&mut self, frame: &mut [f32; VOICE_FRAME]) -> FrameTelemetry {
        for s in frame.iter_mut() {
            *s = sanitize(*s);
        }
        for s in frame.iter_mut() {
            *s = sanitize(self.hpf.step(*s));
        }
        if self.params.voice_only {
            // 1) Neural denoise + raw VAD.
            let raw_vad = self.apply_rnnoise(frame);
            // Fast attack / slower release smoothing.
            let a = if raw_vad > self.vad { 0.55 } else { 0.18 };
            self.vad += (raw_vad - self.vad) * a;
            if !self.vad.is_finite() {
                self.vad = 0.0;
            }
            self.vad = self.vad.clamp(0.0, 1.0);
            // 2) VAD voice gate: require `vad_debounce_frames` consecutive raw
            // hits (a lone blip from a clap / chair scrape must not open it).
            // RNNoise's VAD alone is fooled by loud broadband noise, so a raw
            // hit also needs periodic voiced content (pitch strength).
            let pitch = self.pitch.push_frame(frame);
            let rms_now = frame_rms(frame);
            let raw_above = raw_vad >= self.params.vad_threshold
                && pitch >= self.params.min_harmonicity
                && rms_now > self.params.voice_rms_min;
            self.vad_hits = if raw_above {
                self.vad_hits.saturating_add(1)
            } else {
                0
            };
            let prob_open =
                self.vad >= self.params.vad_threshold && self.vad_hits >= self.params.vad_debounce_frames;
            if prob_open {
                self.voice_hold = self.params.vad_hold_frames;
                self.gate_open = true;
            } else if self.voice_hold > 0 {
                self.voice_hold -= 1;
                self.gate_open = true;
            } else {
                self.gate_open = false;
            }
            // 3) Impulse guard for claps / chair scrapes.
            self.apply_impulse_guard(frame, self.gate_open);
            // 4) Voice gate with ~4 ms attack, ~90 ms release, configurable floor.
            let floor = self.params.gate_floor;
            let target = if self.gate_open { 1.0 } else { floor };
            let mut gain = self.gate_gain;
            if !gain.is_finite() {
                gain = target;
            }
            const VG_ATT: f32 = 0.0052;
            const VG_REL: f32 = 0.00023;
            for s in frame.iter_mut() {
                let a = if target > gain { VG_ATT } else { VG_REL };
                gain += (target - gain) * a;
                *s = sanitize(*s * gain * self.impulse_gain);
            }
            self.gate_gain = gain;
        } else {
            self.gate_open = true;
            self.vad = 0.0;
            self.gate_gain = 1.0;
        }
        // 5) Gain -> compressor with gate-aware makeup -> limiter / soft clip.
        self.apply_gain_comp_limit(frame);
        FrameTelemetry {
            vad: self.vad,
            gate_open: self.gate_open,
            peak: frame_peak(frame),
        }
    }

    /// RNNoise denoise on a 480-sample mono frame. Values are scaled to i16
    /// range as nnnoiseless requires. Returns the raw RNNoise VAD (0..1).
    fn apply_rnnoise(&mut self, frame: &mut [f32; VOICE_FRAME]) -> f32 {
        let st = self
            .rnnoise
            .get_or_insert_with(nnnoiseless::DenoiseState::new);
        let mut inp = [0.0f32; VOICE_FRAME];
        let mut out = [0.0f32; VOICE_FRAME];
        let mut in_sq = 0.0f32;
        for i in 0..VOICE_FRAME {
            let s = frame[i];
            in_sq += s * s;
            inp[i] = s * 32767.0;
        }
        let raw = st.process_frame(&mut out, &inp);
        // First output frame of the RNN is a fade-in artefact: keep dry input for it.
        let first = !self.rnnoise_started;
        self.rnnoise_started = true;
        if !first {
            let in_rms = (in_sq / VOICE_FRAME as f32).sqrt();
            let mut out_sq = 0.0f32;
            for v in out.iter_mut() {
                *v /= 32767.0;
                out_sq += *v * *v;
            }
            let out_rms = (out_sq / VOICE_FRAME as f32).sqrt();
            // NN denoising can overshoot on non-stationary transients (claps,
            // chair scrapes): never let the enhanced frame get louder than the
            // dry frame (bounded gain).
            let ceiling = (in_rms * 1.6).max(0.0005);
            let scale = if out_rms > ceiling && out_rms > 1e-9 {
                ceiling / out_rms
            } else {
                1.0
            };
            for i in 0..VOICE_FRAME {
                frame[i] = sanitize(out[i] * scale);
            }
        }
        if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// Suppress short broadband impulses (hand claps, chair scrapes): a fast
    /// attack with high crest factor and broadband high-frequency energy. Duck
    /// up to -24 dB; only duck hard when speech is not confirmed, or when the
    /// frame is extremely impulsive.
    fn apply_impulse_guard(&mut self, frame: &mut [f32; VOICE_FRAME], voice_open: bool) {
        if !self.impulse_gain.is_finite() || self.impulse_gain <= 0.0 {
            self.impulse_gain = 1.0;
        }
        let mut sq = 0.0f32;
        let mut peak = 0.0f32;
        let mut diff_sq = 0.0f32;
        let mut prev = 0.0f32;
        for (i, &s) in frame.iter().enumerate() {
            let c = sanitize(s);
            sq += c * c;
            peak = peak.max(c.abs());
            if i > 0 {
                let d = c - prev;
                diff_sq += d * d;
            }
            prev = c;
        }
        let rms = (sq / VOICE_FRAME as f32).sqrt();
        let hf_rms = (diff_sq / (VOICE_FRAME - 1) as f32).sqrt();
        let crest = peak / rms.max(1e-5);
        let impulse = (crest > 7.0 && hf_rms > 0.12 && peak > 0.05)
            || (!voice_open && crest > 4.0 && hf_rms > 0.06 && peak > 0.03);
        let target = if impulse { 0.063 } else { 1.0 }; // -24 dB
        let alpha = if impulse { 0.85 } else { 0.02 };
        self.impulse_gain += (target - self.impulse_gain) * alpha;
        if !self.impulse_gain.is_finite() {
            self.impulse_gain = 1.0;
        }
    }

    fn apply_gain_comp_limit(&mut self, frame: &mut [f32; VOICE_FRAME]) {
        let gain_target = 10f32.powf(self.params.gain_db / 20.0);
        if !self.gain_lin_cur.is_finite() || self.gain_lin_cur <= 0.0 {
            self.gain_lin_cur = gain_target;
        }
        if !self.comp_env_db.is_finite() {
            self.comp_env_db = -60.0;
        }
        if !self.lim_gain.is_finite() || self.lim_gain <= 0.0 {
            self.lim_gain = 1.0;
        }
        let threshold = self.params.comp_threshold_db;
        let slope = 1.0 - 1.0 / self.params.comp_ratio;
        let lim_thresh = self.params.limiter_threshold;
        // Makeup follows the voice gate so noise between words is not lifted.
        let gate_activity = if self.params.voice_only {
            ((self.gate_gain - self.params.gate_floor) / (1.0 - self.params.gate_floor).max(1e-3))
                .clamp(0.0, 1.0)
        } else {
            1.0
        };
        let makeup_db = self.params.makeup_db * gate_activity;
        const KNEE_DB: f32 = 6.0;
        const HALF_KNEE: f32 = KNEE_DB * 0.5;
        const COMP_ATT: f32 = 0.00692; // ~3 ms
        const COMP_REL: f32 = 0.000231; // ~90 ms
        const LIM_ATT: f32 = 0.0408;
        const LIM_REL: f32 = 0.00052;
        for s in frame.iter_mut() {
            let mut v = if s.is_finite() { *s } else { 0.0 };
            self.gain_lin_cur += (gain_target - self.gain_lin_cur) * 0.01;
            v *= self.gain_lin_cur;
            // Soft-knee compressor envelope follower.
            let in_db = 20.0 * v.abs().max(1e-7).log10();
            let alpha = if in_db > self.comp_env_db {
                COMP_ATT
            } else {
                COMP_REL
            };
            self.comp_env_db += (in_db - self.comp_env_db) * alpha;
            let over = self.comp_env_db - threshold;
            let gr_db = if over <= -HALF_KNEE {
                0.0
            } else if over >= HALF_KNEE {
                over * slope
            } else {
                let t = over + HALF_KNEE;
                (t * t) / (2.0 * KNEE_DB) * slope
            };
            if !gr_db.is_finite() {
                v = 0.0;
            } else {
                v *= 10f32.powf((makeup_db - gr_db) / 20.0);
            }
            if !v.is_finite() {
                v = 0.0;
            }
            // Final limiter: fast attack, slow release, then soft-clip guard.
            let abs_v = v.abs();
            let desired_lim = if abs_v > lim_thresh {
                lim_thresh / abs_v
            } else {
                1.0
            };
            let lim_alpha = if desired_lim < self.lim_gain {
                LIM_ATT
            } else {
                LIM_REL
            };
            self.lim_gain += (desired_lim - self.lim_gain) * lim_alpha;
            if !self.lim_gain.is_finite() || self.lim_gain <= 0.0 {
                self.lim_gain = 1.0;
            }
            v *= self.lim_gain;
            if v.abs() > 0.95 {
                v = v.signum() * (0.95 + 0.04 * ((v.abs() - 0.95) * 25.0).tanh());
            }
            *s = sanitize(v);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|s| s * s).sum::<f32>() / v.len().max(1) as f32).sqrt()
    }

    fn lcg_noise(seed: u32, len: usize, amp: f32) -> Vec<f32> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((state >> 8) as f32 / 16_777_216.0 * 2.0 - 1.0) * amp
            })
            .collect()
    }

    fn tone_frame(freq: f32, amp: f32, phase: &mut f32) -> [f32; VOICE_FRAME] {
        let w = std::f32::consts::TAU * freq / VOICE_SR as f32;
        let mut frame = [0.0f32; VOICE_FRAME];
        for s in frame.iter_mut() {
            *s = amp * phase.sin();
            *phase += w;
            if *phase > std::f32::consts::TAU {
                *phase -= std::f32::consts::TAU;
            }
        }
        frame
    }

    /// Speech-like synthetic voiced signal: harmonic stack on `f0` with rough
    /// formant boosts around 600 Hz and 1.1 kHz, normalized to `amp` peak.
    fn voiced_signal(frames: usize, f0: f32, amp: f32) -> Vec<f32> {
        let n = frames * VOICE_FRAME;
        let mut v = vec![0.0f32; n];
        for (i, s) in v.iter_mut().enumerate() {
            let t = i as f32 / VOICE_SR as f32;
            let mut acc = 0.0f32;
            for k in 1..=30 {
                let fk = f0 * k as f32;
                if fk > 5200.0 {
                    break;
                }
                let w = 1.0 / k as f32
                    * (1.0
                        + 1.6 * (-((fk - 600.0) / 250.0).powi(2)).exp()
                        + 1.2 * (-((fk - 1100.0) / 300.0).powi(2)).exp());
                acc += w * (std::f32::consts::TAU * fk * t).sin();
            }
            *s = acc;
        }
        let peak = v.iter().fold(0.0f32, |m, x| m.max(x.abs())).max(1e-6);
        for s in v.iter_mut() {
            *s *= amp / peak;
        }
        v
    }

    #[test]
    fn silence_in_gives_near_silence_out() {
        let mut chain = VoiceChain::new(VoiceDspParams::default());
        for _ in 0..80 {
            let mut frame = [0.0f32; VOICE_FRAME];
            let tel = chain.process_mono_frame(&mut frame);
            assert!(!tel.gate_open, "gate must stay closed on silence");
            assert!(tel.vad.is_finite() && (0.0..=1.0).contains(&tel.vad));
            assert!(tel.peak.is_finite());
            assert!(
                frame.iter().all(|s| s.is_finite() && s.abs() < 1e-3),
                "silence leaked through: peak {}",
                tel.peak
            );
        }
    }

    #[test]
    fn white_noise_is_strongly_attenuated() {
        let mut chain = VoiceChain::new(VoiceDspParams::default());
        let frames = 150;
        let noise = lcg_noise(0x1234_5678, VOICE_FRAME * frames, 0.2);
        let in_rms = rms(&noise);
        assert!(in_rms > 0.08, "test noise too quiet: {in_rms}");
        let mut out_sq = 0.0f64;
        let mut out_count = 0usize;
        let mut open_frames = 0usize;
        for (fi, chunk) in noise.chunks_exact(VOICE_FRAME).enumerate() {
            let mut frame = [0.0f32; VOICE_FRAME];
            frame.copy_from_slice(chunk);
            let tel = chain.process_mono_frame(&mut frame);
            assert!(
                frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0),
                "non-finite or out-of-range sample on frame {fi}"
            );
            if tel.gate_open {
                open_frames += 1;
            }
            if fi >= 60 {
                out_sq += frame.iter().map(|s| f64::from(*s) * f64::from(*s)).sum::<f64>();
                out_count += VOICE_FRAME;
            }
        }
        let out_rms = (out_sq / out_count as f64).sqrt() as f32;
        assert!(
            out_rms < in_rms * 0.1,
            "white noise not attenuated enough: in {in_rms:.4} out {out_rms:.4}"
        );
        assert!(open_frames <= 1, "VAD gate opened on pure noise: {open_frames} frames");
    }

    #[test]
    fn tones_do_not_explode_and_stay_bounded() {
        for &freq in &[220.0f32, 440.0] {
            let mut chain = VoiceChain::new(VoiceDspParams::default());
            let mut phase = 0.0f32;
            let mut peak_out = 0.0f32;
            for _ in 0..80 {
                let mut frame = tone_frame(freq, 0.25, &mut phase);
                let tel = chain.process_mono_frame(&mut frame);
                assert!(tel.vad.is_finite() && (0.0..=1.0).contains(&tel.vad));
                assert!(tel.peak.is_finite() && tel.peak <= 1.0);
                for s in frame.iter() {
                    assert!(s.is_finite(), "{freq} Hz tone produced a non-finite sample");
                    assert!(s.abs() <= 1.0, "{freq} Hz tone exceeded full scale: {s}");
                }
                peak_out = peak_out.max(tel.peak);
            }
            assert!(peak_out.is_finite() && peak_out <= 1.0);
        }
    }

    #[test]
    fn limiter_keeps_output_within_full_scale() {
        let params = VoiceDspParams {
            voice_only: false,
            gain_db: 20.0,
            makeup_db: 12.0,
            ..VoiceDspParams::default()
        };
        let mut chain = VoiceChain::new(params);
        let mut phase = 0.0f32;
        let mut peak = 0.0f32;
        for _ in 0..120 {
            let mut frame = tone_frame(300.0, 0.98, &mut phase);
            let tel = chain.process_mono_frame(&mut frame);
            for s in frame.iter() {
                assert!(s.is_finite(), "limiter produced a non-finite sample");
                assert!(s.abs() <= 1.0, "limiter let a sample past full scale: {s}");
                peak = peak.max(s.abs());
            }
            assert!(tel.peak <= 1.0);
        }
        assert!(peak <= 1.0 && peak > 0.5, "limiter test signal unexpectedly quiet: {peak}");
    }

    #[test]
    fn moderate_signal_is_lifted_without_clipping() {
        let params = VoiceDspParams {
            voice_only: false,
            ..VoiceDspParams::default()
        };
        let mut chain = VoiceChain::new(params);
        let mut phase = 0.0f32;
        let mut in_sq = 0.0f32;
        let mut out_sq = 0.0f32;
        let frames = 100;
        for _ in 0..frames {
            let mut frame = tone_frame(440.0, 0.1, &mut phase);
            for s in frame.iter() {
                in_sq += s * s;
            }
            let tel = chain.process_mono_frame(&mut frame);
            assert!(tel.peak <= 1.0);
            for s in frame.iter() {
                assert!(s.is_finite() && s.abs() <= 1.0);
                out_sq += s * s;
            }
        }
        let in_rms = (in_sq / (frames * VOICE_FRAME) as f32).sqrt();
        let out_rms = (out_sq / (frames * VOICE_FRAME) as f32).sqrt();
        assert!(
            out_rms > in_rms,
            "makeup gain should lift a moderate signal: in {in_rms:.4} out {out_rms:.4}"
        );
    }

    #[test]
    fn invalid_params_and_inputs_stay_finite() {
        let params = VoiceDspParams {
            vad_threshold: f32::NAN,
            gate_floor: f32::NAN,
            hpf_hz: f32::NAN,
            gain_db: f32::INFINITY,
            comp_threshold_db: f32::NEG_INFINITY,
            comp_ratio: f32::NAN,
            makeup_db: f32::NAN,
            limiter_threshold: f32::NAN,
            ..VoiceDspParams::default()
        };
        let mut chain = VoiceChain::new(params);
        let mut frame = [0.0f32; VOICE_FRAME];
        frame[0] = f32::NAN;
        frame[1] = f32::INFINITY;
        frame[2] = f32::NEG_INFINITY;
        frame[3] = 5.0;
        frame[4] = -7.0;
        let tel = chain.process_mono_frame(&mut frame);
        assert!(tel.vad.is_finite() && tel.peak.is_finite() && tel.peak <= 1.0);
        assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn voiced_signal_opens_gate_and_passes_audio() {
        let mut chain = VoiceChain::new(VoiceDspParams::default());
        let sig = voiced_signal(80, 125.0, 0.2);
        let in_rms = rms(&sig);
        let mut out_tail: Vec<f32> = Vec::new();
        let mut open_tail = 0usize;
        for (fi, chunk) in sig.chunks_exact(VOICE_FRAME).enumerate() {
            let mut frame = [0.0f32; VOICE_FRAME];
            frame.copy_from_slice(chunk);
            let tel = chain.process_mono_frame(&mut frame);
            assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            if fi >= 10 {
                if tel.gate_open {
                    open_tail += 1;
                }
                out_tail.extend_from_slice(&frame);
            }
        }
        assert!(
            open_tail >= 65,
            "gate should stay open on voiced speech: {open_tail}/70 frames"
        );
        let out_rms = rms(&out_tail);
        assert!(
            out_rms > in_rms * 0.5,
            "voiced speech should pass audibly: in {in_rms:.4} out {out_rms:.4}"
        );
        assert!(out_rms <= 1.0);
    }

    #[test]
    fn voiced_speech_in_noise_opens_gate() {
        let mut chain = VoiceChain::new(VoiceDspParams::default());
        let mut sig = voiced_signal(80, 125.0, 0.08);
        let nz = lcg_noise(0x600d_f00d, sig.len(), 0.05);
        for (a, b) in sig.iter_mut().zip(nz.iter()) {
            *a += *b;
        }
        let mut open_tail = 0usize;
        let mut total_tail = 0usize;
        for (fi, chunk) in sig.chunks_exact(VOICE_FRAME).enumerate() {
            let mut frame = [0.0f32; VOICE_FRAME];
            frame.copy_from_slice(chunk);
            let tel = chain.process_mono_frame(&mut frame);
            assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            if fi >= 10 {
                total_tail += 1;
                if tel.gate_open {
                    open_tail += 1;
                }
            }
        }
        assert!(
            open_tail * 10 >= total_tail * 9,
            "gate should open for quiet speech over noise: {open_tail}/{total_tail}"
        );
    }

    #[test]
    fn lowpassed_fan_like_noise_stays_mostly_closed() {
        let mut chain = VoiceChain::new(VoiceDspParams::default());
        let wn = lcg_noise(0x0f0f_1234, VOICE_FRAME * 150, 0.3);
        let mut lp = 0.0f32;
        let sig: Vec<f32> = wn
            .iter()
            .map(|&w| {
                lp = lp * 0.92 + w * 0.08;
                lp
            })
            .collect();
        let in_rms = rms(&sig);
        let mut open_frames = 0usize;
        let mut out_tail: Vec<f32> = Vec::new();
        for (fi, chunk) in sig.chunks_exact(VOICE_FRAME).enumerate() {
            let mut frame = [0.0f32; VOICE_FRAME];
            frame.copy_from_slice(chunk);
            let tel = chain.process_mono_frame(&mut frame);
            assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            if tel.gate_open {
                open_frames += 1;
            }
            if fi >= 60 {
                out_tail.extend_from_slice(&frame);
            }
        }
        let out_rms = rms(&out_tail);
        assert!(
            open_frames <= 10,
            "fan-like noise opened the gate too often: {open_frames}/150 frames"
        );
        assert!(
            out_rms < in_rms * 0.1,
            "fan-like noise not attenuated: in {in_rms:.4} out {out_rms:.4}"
        );
    }
}
