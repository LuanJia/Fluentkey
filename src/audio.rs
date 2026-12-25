//! Lightweight Windows WinMM (`waveIn`) microphone recorder producing
//! 16-bit 16 kHz mono PCM WAV audio compatible with DeepSeek ASR (`/v1/tools/asr`)
//! and OpenAI-compatible `/v1/audio/transcriptions`.
//!
//! Zero audio handles or threads remain alive when idle.

use anyhow::{bail, ensure, Context, Result};
use std::{
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Media::{
        Audio::{
            waveInAddBuffer, waveInClose, waveInGetNumDevs, waveInOpen, waveInPrepareHeader,
            waveInReset, waveInStart, waveInStop, waveInUnprepareHeader, CALLBACK_EVENT, HWAVEIN,
            WAVEFORMATEX, WAVEHDR, WAVE_FORMAT_PCM, WAVE_MAPPER, WHDR_DONE,
        },
        MMSYSERR_NOERROR,
    },
    System::Threading::{CreateEventW, SetEvent, WaitForSingleObject},
};

pub const SAMPLE_RATE: u32 = 16_000;
pub const CHANNELS: u16 = 1;
pub const BITS_PER_SAMPLE: u16 = 16;
pub const BYTES_PER_SECOND: usize =
    (SAMPLE_RATE as usize) * (CHANNELS as usize) * (BITS_PER_SAMPLE as usize / 8);

/// Keep recordings slightly under DeepSeek ASR's 120-second limit (~3.6 MiB WAV).
pub const MAX_RECORDING_SECS: u64 = 118;
pub const MAX_PCM_BYTES: usize = BYTES_PER_SECOND * (MAX_RECORDING_SECS as usize);
/// DeepSeek ASR maximum upload size (8 MiB).
pub const MAX_WAV_BYTES: usize = 8 * 1024 * 1024;
/// Ignore accidental quick taps shorter than 250 ms.
pub const MIN_RECORDING_MS: u64 = 250;

const BUFFER_COUNT: usize = 6;
/// 50 ms per chunk = 800 samples = 1600 bytes at 16 kHz / 16-bit mono.
const BUFFER_BYTES: usize = BYTES_PER_SECOND / 20;

#[derive(Debug, Clone)]
pub struct RecordedAudio {
    pub wav: Vec<u8>,
    pub duration_ms: u64,
    pub auto_stopped: bool,
}

/// Encode raw 16-bit little-endian mono 16 kHz PCM samples into a standard 44-byte header WAV.
pub fn encode_wav(pcm: &[u8]) -> Vec<u8> {
    let data_len = pcm.len().min(u32::MAX as usize - 36) as u32;
    let riff_len = 36u32.saturating_add(data_len);
    let byte_rate = SAMPLE_RATE * (CHANNELS as u32) * (BITS_PER_SAMPLE as u32 / 8);
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);

    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_len.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format tag
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm[..data_len as usize]);
    wav
}

/// Generate a valid silent 16 kHz 16-bit mono WAV clip for ASR endpoint connectivity tests.
pub fn silent_test_wav(duration_ms: u32) -> Vec<u8> {
    let samples = (SAMPLE_RATE as u64 * duration_ms as u64 / 1000) as usize;
    let pcm = vec![0u8; samples * 2];
    encode_wav(&pcm)
}

/// Compute normalized visual audio level (`0..=100`) from 16-bit little-endian PCM bytes.
pub fn pcm_level(pcm: &[u8]) -> u8 {
    if pcm.len() < 2 {
        return 0;
    }
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    for chunk in pcm.chunks_exact(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]) as f64 / 32768.0;
        sum_sq += sample * sample;
        count += 1;
    }
    if count == 0 {
        return 0;
    }
    let rms = (sum_sq / count as f64).sqrt();
    // Apply gentle sqrt boost so normal speaking volume reads nicely in 20..85 range.
    let boosted = (rms * 4.2).min(1.0).powf(0.65);
    (boosted * 100.0).round().clamp(0.0, 100.0) as u8
}

fn format_mm_error(code: u32) -> String {
    match code {
        2 => "未找到可用的麦克风设备".into(),
        4 => "麦克风正被其他程序独占占用".into(),
        32 => "麦克风不支持 16 kHz PCM 录音格式".into(),
        _ => format!("无法启动录音（错误码 {code}），请检查系统麦克风权限"),
    }
}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}

pub struct AudioRecorder {
    stop_flag: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
    level: Arc<AtomicU8>,
    event: HANDLE,
    started: Instant,
    worker: Option<JoinHandle<Result<RecordedAudio>>>,
}

impl AudioRecorder {
    pub fn start(on_auto_stop: impl FnOnce() + Send + 'static) -> Result<Self> {
        let num_devs = unsafe { waveInGetNumDevs() };
        ensure!(num_devs > 0, "未检测到可用的麦克风设备，请检查系统音频输入设置");

        let event = unsafe { CreateEventW(null(), 0, 0, null()) };
        ensure!(!event.is_null(), "无法创建录音事件句柄");

        let stop_flag = Arc::new(AtomicBool::new(false));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let level = Arc::new(AtomicU8::new(0));

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let worker_stop = stop_flag.clone();
        let worker_cancel = cancel_flag.clone();
        let worker_level = level.clone();
        let worker_event = SendHandle(event);

        let worker = thread::Builder::new()
            .name("fluentkey-audio".into())
            .spawn(move || {
                run_capture_loop(
                    worker_event,
                    worker_stop,
                    worker_cancel,
                    worker_level,
                    init_tx,
                    on_auto_stop,
                )
            })
            .context("无法启动录音线程");

        let worker = match worker {
            Ok(w) => w,
            Err(err) => {
                unsafe {
                    CloseHandle(event);
                }
                return Err(err);
            }
        };

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop_flag,
                cancel_flag,
                level,
                event,
                started: Instant::now(),
                worker: Some(worker),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                unsafe {
                    CloseHandle(event);
                }
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                unsafe {
                    CloseHandle(event);
                }
                bail!("录音初始化异常中止")
            }
        }
    }

    pub fn level_handle(&self) -> Arc<AtomicU8> {
        self.level.clone()
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn stop(mut self) -> Result<RecordedAudio> {
        self.stop_flag.store(true, Ordering::SeqCst);
        unsafe {
            SetEvent(self.event);
        }
        let result = match self.worker.take() {
            Some(handle) => handle
                .join()
                .map_err(|_| anyhow::anyhow!("录音线程异常退出"))?,
            None => bail!("录音未启动"),
        };
        unsafe {
            CloseHandle(self.event);
        }
        self.event = null_mut();
        result
    }

    pub fn cancel(mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        unsafe {
            SetEvent(self.event);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if !self.event.is_null() {
            unsafe {
                CloseHandle(self.event);
            }
            self.event = null_mut();
        }
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.stop_flag.store(true, Ordering::SeqCst);
        if !self.event.is_null() {
            unsafe {
                SetEvent(self.event);
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if !self.event.is_null() {
            unsafe {
                CloseHandle(self.event);
            }
            self.event = null_mut();
        }
    }
}

fn run_capture_loop(
    event: SendHandle,
    stop_flag: Arc<AtomicBool>,
    cancel_flag: Arc<AtomicBool>,
    level: Arc<AtomicU8>,
    init_tx: std::sync::mpsc::SyncSender<Result<()>>,
    on_auto_stop: impl FnOnce(),
) -> Result<RecordedAudio> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: BYTES_PER_SECOND as u32,
        nBlockAlign: CHANNELS * (BITS_PER_SAMPLE / 8),
        wBitsPerSample: BITS_PER_SAMPLE,
        cbSize: 0,
    };

    let mut hwi: HWAVEIN = null_mut();
    let open_res = unsafe {
        waveInOpen(
            &mut hwi,
            WAVE_MAPPER,
            &format,
            event.0 as usize,
            0,
            CALLBACK_EVENT,
        )
    };
    if open_res != MMSYSERR_NOERROR || hwi.is_null() {
        let err = anyhow::anyhow!(format_mm_error(open_res));
        let _ = init_tx.send(Err(anyhow::anyhow!("{err}")));
        return Err(err);
    }

    // Heap-boxed buffers & headers so pointers handed to WinMM stay pinned in memory.
    let mut buffers: Vec<Box<[u8; BUFFER_BYTES]>> = (0..BUFFER_COUNT)
        .map(|_| Box::new([0u8; BUFFER_BYTES]))
        .collect();
    let mut headers: Vec<Box<WAVEHDR>> = Vec::with_capacity(BUFFER_COUNT);
    for (idx, buf) in buffers.iter_mut().enumerate() {
        let mut hdr: Box<WAVEHDR> = Box::new(unsafe { zeroed() });
        hdr.lpData = buf.as_mut_ptr();
        hdr.dwBufferLength = BUFFER_BYTES as u32;
        hdr.dwUser = idx;
        let prep = unsafe { waveInPrepareHeader(hwi, &mut *hdr, size_of::<WAVEHDR>() as u32) };
        if prep != MMSYSERR_NOERROR {
            cleanup_wavein(hwi, &mut headers);
            let err = anyhow::anyhow!(format_mm_error(prep));
            let _ = init_tx.send(Err(anyhow::anyhow!("{err}")));
            return Err(err);
        }
        let add = unsafe { waveInAddBuffer(hwi, &mut *hdr, size_of::<WAVEHDR>() as u32) };
        if add != MMSYSERR_NOERROR {
            headers.push(hdr);
            cleanup_wavein(hwi, &mut headers);
            let err = anyhow::anyhow!(format_mm_error(add));
            let _ = init_tx.send(Err(anyhow::anyhow!("{err}")));
            return Err(err);
        }
        headers.push(hdr);
    }

    let start_res = unsafe { waveInStart(hwi) };
    if start_res != MMSYSERR_NOERROR {
        cleanup_wavein(hwi, &mut headers);
        let err = anyhow::anyhow!(format_mm_error(start_res));
        let _ = init_tx.send(Err(anyhow::anyhow!("{err}")));
        return Err(err);
    }

    let _ = init_tx.send(Ok(()));

    let mut pcm = Vec::<u8>::with_capacity(BYTES_PER_SECOND * 8);
    let mut auto_stopped = false;
    let mut on_auto_stop = Some(on_auto_stop);

    while !stop_flag.load(Ordering::SeqCst) {
        unsafe {
            WaitForSingleObject(event.0, 60);
        }
        for (idx, hdr) in headers.iter_mut().enumerate() {
            if (hdr.dwFlags & WHDR_DONE) != 0 {
                let recorded = (hdr.dwBytesRecorded as usize).min(BUFFER_BYTES);
                if recorded > 0 && !cancel_flag.load(Ordering::SeqCst) {
                    let slice = &buffers[idx][..recorded];
                    level.store(pcm_level(slice), Ordering::Relaxed);
                    let remaining = MAX_PCM_BYTES.saturating_sub(pcm.len());
                    let take = recorded.min(remaining);
                    pcm.extend_from_slice(&slice[..take]);
                }
                hdr.dwBytesRecorded = 0;
                if !stop_flag.load(Ordering::SeqCst) && pcm.len() < MAX_PCM_BYTES {
                    unsafe {
                        waveInAddBuffer(hwi, &mut **hdr, size_of::<WAVEHDR>() as u32);
                    }
                }
            }
        }
        if pcm.len() >= MAX_PCM_BYTES {
            auto_stopped = true;
            if let Some(cb) = on_auto_stop.take() {
                cb();
            }
            break;
        }
    }

    // Stop and reset WinMM so any partially filled active buffer is flushed with WHDR_DONE.
    unsafe {
        waveInStop(hwi);
        waveInReset(hwi);
    }

    if !cancel_flag.load(Ordering::SeqCst) {
        for (idx, hdr) in headers.iter_mut().enumerate() {
            let recorded = (hdr.dwBytesRecorded as usize).min(BUFFER_BYTES);
            if recorded > 0 {
                let remaining = MAX_PCM_BYTES.saturating_sub(pcm.len());
                let take = recorded.min(remaining);
                pcm.extend_from_slice(&buffers[idx][..take]);
                hdr.dwBytesRecorded = 0;
            }
        }
    }

    cleanup_wavein(hwi, &mut headers);
    level.store(0, Ordering::Relaxed);

    if cancel_flag.load(Ordering::SeqCst) {
        return Ok(RecordedAudio {
            wav: Vec::new(),
            duration_ms: 0,
            auto_stopped: false,
        });
    }

    let duration_ms = ((pcm.len() as u64) * 1000) / (BYTES_PER_SECOND as u64);
    let wav = encode_wav(&pcm);
    Ok(RecordedAudio {
        wav,
        duration_ms,
        auto_stopped,
    })
}

fn cleanup_wavein(hwi: HWAVEIN, headers: &mut [Box<WAVEHDR>]) {
    unsafe {
        waveInReset(hwi);
        for hdr in headers.iter_mut() {
            waveInUnprepareHeader(hwi, &mut **hdr, size_of::<WAVEHDR>() as u32);
        }
        waveInClose(hwi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_matches_16khz_16bit_mono_pcm_spec() {
        let pcm = vec![0x34u8, 0x12, 0x78, 0x56];
        let wav = encode_wav(&pcm);
        assert_eq!(wav.len(), 44 + 4);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 40);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 4);
        assert_eq!(&wav[44..], &pcm[..]);
    }

    #[test]
    fn silent_test_wav_and_max_length_stay_within_deepseek_limits() {
        let test_clip = silent_test_wav(300);
        assert_eq!(test_clip.len(), 44 + 16_000 * 3 / 10 * 2);
        const {
            assert!(MAX_PCM_BYTES + 44 < MAX_WAV_BYTES);
        }
    }

    #[test]
    fn pcm_level_distinguishes_silence_from_signal() {
        let silence = vec![0u8; 320];
        assert_eq!(pcm_level(&silence), 0);
        let mut loud = Vec::with_capacity(320);
        for _ in 0..160 {
            loud.extend_from_slice(&12000i16.to_le_bytes());
        }
        assert!(pcm_level(&loud) > 50);
    }
}
