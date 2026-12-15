use std::mem::ManuallyDrop;
use std::ptr::copy_nonoverlapping;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFShutdown,
    MFStartup, MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFSTARTUP_NOSOCKET, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_USER_DATA,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};

const CLSID_AAC_MFT_ENCODER: GUID = GUID::from_u128(0x93AF0C51_2275_45D2_A35B_F2BA21CAED00);
const MF_API_VERSION: u32 = 0x0002_0070;
pub const AAC_FRAME_SAMPLES: usize = 1024;
const PCM_FRAME_BYTES_48K_STEREO: usize = AAC_FRAME_SAMPLES * 4;

pub struct AacEncoder {
    mft: Option<IMFTransform>,
    asc: [u8; 2],
    pcm_pending: Vec<i16>,
    next_pts_hns: i64,
    mf_started: bool,
    co_inited: bool,
}

impl AacEncoder {
    pub fn new_48k_stereo() -> Result<Self, String> {
        unsafe {
            let co_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let co_inited = co_hr.is_ok();
            let _ = MFStartup(MF_API_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup thất bại: {e}"))?;

            let init_res: Result<(IMFTransform, [u8; 2]), String> = (|| {
                let mft: IMFTransform =
                    CoCreateInstance(&CLSID_AAC_MFT_ENCODER, None, CLSCTX_INPROC_SERVER)
                        .map_err(|e| format!("Không tạo được AAC MFT encoder: {e}"))?;

                let in_mt: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| format!("MFCreateMediaType input thất bại: {e}"))?;
                in_mt
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| format!("SetGUID major input: {e}"))?;
                in_mt
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                    .map_err(|e| format!("SetGUID pcm input: {e}"))?;
                in_mt
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| format!("SetUINT32 bits input: {e}"))?;
                in_mt
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)
                    .map_err(|e| format!("SetUINT32 rate input: {e}"))?;
                in_mt
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)
                    .map_err(|e| format!("SetUINT32 ch input: {e}"))?;
                mft.SetInputType(0, &in_mt, 0)
                    .map_err(|e| format!("AAC MFT SetInputType thất bại: {e}"))?;

                let out_mt: IMFMediaType = MFCreateMediaType()
                    .map_err(|e| format!("MFCreateMediaType output thất bại: {e}"))?;
                out_mt
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| format!("SetGUID major output: {e}"))?;
                out_mt
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                    .map_err(|e| format!("SetGUID aac output: {e}"))?;
                out_mt
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| format!("SetUINT32 bits output: {e}"))?;
                out_mt
                    .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, 48_000)
                    .map_err(|e| format!("SetUINT32 rate output: {e}"))?;
                out_mt
                    .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)
                    .map_err(|e| format!("SetUINT32 ch output: {e}"))?;
                out_mt
                    .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000) // 192 kbps = 24000 bytes/sec
                    .map_err(|e| format!("SetUINT32 avg bytes/sec output: {e}"))?;
                out_mt
                    .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0) // raw AAC-LC frames for MP4 mdat
                    .map_err(|e| format!("SetUINT32 payload type output: {e}"))?;
                mft.SetOutputType(0, &out_mt, 0)
                    .map_err(|e| format!("AAC MFT SetOutputType thất bại: {e}"))?;

                // AudioSpecificConfig is stored after the 12-byte HEAACWAVEINFO header.
                let mut asc = [0x11u8, 0x90u8]; // AAC-LC 48kHz Stereo fallback
                if let Ok(cur_out) = mft.GetOutputCurrentType(0) {
                    if let Ok(len) = cur_out.GetBlobSize(&MF_MT_USER_DATA) {
                        if len >= 14 && len <= 128 {
                            let mut ud = vec![0u8; len as usize];
                            if cur_out.GetBlob(&MF_MT_USER_DATA, &mut ud, None).is_ok() {
                                asc = [ud[12], ud[13]];
                            }
                        }
                    }
                }

                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

                Ok((mft, asc))
            })();

            match init_res {
                Ok((mft, asc)) => Ok(Self {
                    mft: Some(mft),
                    asc,
                    pcm_pending: Vec::with_capacity(AAC_FRAME_SAMPLES * 4),
                    next_pts_hns: 0,
                    mf_started: true,
                    co_inited,
                }),
                Err(e) => {
                    let _ = MFShutdown();
                    if co_inited {
                        CoUninitialize();
                    }
                    Err(e)
                }
            }
        }
    }

    pub fn audio_specific_config(&self) -> [u8; 2] {
        self.asc
    }

    pub fn push_pcm_i16(
        &mut self,
        stereo_samples: &[i16],
        out_packets: &mut Vec<Vec<u8>>,
    ) -> Result<(), String> {
        self.pcm_pending.extend_from_slice(stereo_samples);
        let needed_i16 = AAC_FRAME_SAMPLES * 2;
        if self.pcm_pending.len() < needed_i16 {
            return Ok(());
        }

        let Some(ref mft) = self.mft else {
            return Err("AAC MFT chưa sẵn sàng".to_owned());
        };

        let mut consumed = 0usize;
        while self.pcm_pending.len().saturating_sub(consumed) >= needed_i16 {
            let chunk = &self.pcm_pending[consumed..consumed + needed_i16];
            unsafe {
                let in_buf: IMFMediaBuffer =
                    MFCreateMemoryBuffer(PCM_FRAME_BYTES_48K_STEREO as u32)
                        .map_err(|e| format!("MFCreateMemoryBuffer in: {e}"))?;
                let mut ptr = std::ptr::null_mut();
                in_buf
                    .Lock(&mut ptr, None, None)
                    .map_err(|e| format!("Buffer Lock in: {e}"))?;
                copy_nonoverlapping(
                    chunk.as_ptr() as *const u8,
                    ptr,
                    PCM_FRAME_BYTES_48K_STEREO,
                );
                let _ = in_buf.Unlock();
                in_buf
                    .SetCurrentLength(PCM_FRAME_BYTES_48K_STEREO as u32)
                    .map_err(|e| format!("SetCurrentLength in: {e}"))?;

                let in_sample: IMFSample =
                    MFCreateSample().map_err(|e| format!("MFCreateSample in: {e}"))?;
                in_sample
                    .AddBuffer(&in_buf)
                    .map_err(|e| format!("AddBuffer in: {e}"))?;
                let dur_hns = 213_333i64; // 1024 / 48000 * 10^7
                let _ = in_sample.SetSampleTime(self.next_pts_hns);
                let _ = in_sample.SetSampleDuration(dur_hns);
                self.next_pts_hns += dur_hns;

                mft.ProcessInput(0, &in_sample, 0)
                    .map_err(|e| format!("AAC ProcessInput: {e}"))?;
            }
            consumed += needed_i16;
            self.drain_outputs(out_packets)?;
        }

        if consumed > 0 {
            self.pcm_pending.drain(0..consumed);
        }
        Ok(())
    }

    pub fn flush(&mut self, out_packets: &mut Vec<Vec<u8>>) -> Result<(), String> {
        if !self.pcm_pending.is_empty() {
            let rem = self.pcm_pending.len() % (AAC_FRAME_SAMPLES * 2);
            if rem > 0 {
                let pad = (AAC_FRAME_SAMPLES * 2) - rem;
                self.pcm_pending.resize(self.pcm_pending.len() + pad, 0);
            }
            let leftover = std::mem::take(&mut self.pcm_pending);
            self.push_pcm_i16(&leftover, out_packets)?;
        }
        if let Some(ref mft) = self.mft {
            unsafe {
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
        }
        self.drain_outputs(out_packets)
    }

    fn drain_outputs(&self, out_packets: &mut Vec<Vec<u8>>) -> Result<(), String> {
        let Some(ref mft) = self.mft else {
            return Ok(());
        };
        unsafe {
            loop {
                let out_buf: IMFMediaBuffer = MFCreateMemoryBuffer(4096)
                    .map_err(|e| format!("MFCreateMemoryBuffer out: {e}"))?;
                let out_sample: IMFSample =
                    MFCreateSample().map_err(|e| format!("MFCreateSample out: {e}"))?;
                out_sample
                    .AddBuffer(&out_buf)
                    .map_err(|e| format!("AddBuffer out: {e}"))?;

                let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(out_sample)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = mft.ProcessOutput(0, &mut bufs, &mut status);

                let maybe_sample = ManuallyDrop::take(&mut bufs[0].pSample);
                let _ = ManuallyDrop::take(&mut bufs[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(samp) = maybe_sample {
                            if let Ok(contig) = samp.ConvertToContiguousBuffer() {
                                let mut op = std::ptr::null_mut();
                                let mut cur_len = 0u32;
                                if contig.Lock(&mut op, None, Some(&mut cur_len)).is_ok()
                                    && !op.is_null()
                                    && cur_len > 0
                                {
                                    let pkt = std::slice::from_raw_parts(op, cur_len as usize)
                                        .to_vec();
                                    let _ = contig.Unlock();
                                    out_packets.push(pkt);
                                }
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => return Err(format!("AAC ProcessOutput: {e}")),
                }
            }
        }
        Ok(())
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        self.mft.take();
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.co_inited {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_mft_encodes_48khz_stereo_pcm_frames() {
        let mut enc = match AacEncoder::new_48k_stereo() {
            Ok(e) => e,
            Err(err) if std::env::var_os("CI").is_some() && err.contains("0x80040154") => {
                // Windows Server Datacenter CI runner may omit Desktop Experience AAC MFT.
                return;
            }
            Err(err) => panic!("AAC MFT should initialize: {err:?}"),
        };
        let asc = enc.audio_specific_config();
        assert_ne!(asc, [0, 0]);

        let mut pcm = vec![0i16; AAC_FRAME_SAMPLES * 2 * 4];
        for (i, s) in pcm.iter_mut().enumerate() {
            *s = (((i % 200) as i32 - 100) * 120) as i16;
        }
        let mut out = Vec::new();
        enc.push_pcm_i16(&pcm, &mut out).expect("encode ok");
        enc.flush(&mut out).expect("flush ok");
        assert!(out.len() >= 3, "expected >= 3 raw AAC frames, got {}", out.len());
        assert!(out.iter().all(|p| p.len() > 10));
    }
}
