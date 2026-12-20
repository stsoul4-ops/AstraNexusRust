use std::ffi::c_void;
use std::ptr;

use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFByteStream, IMFMediaBuffer, IMFSample, IMFSourceReader,
    MF_BYTESTREAM_CONTENT_TYPE, MF_BYTESTREAM_ORIGIN_NAME, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_PD_DURATION, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFAudioFormat_Float, MFCreateAttributes, MFCreateMFByteStreamOnStream, MFCreateMediaType,
    MFCreateSourceReaderFromByteStream, MFMediaType_Audio, MFMediaType_Video, MFSTARTUP_NOSOCKET,
    MFShutdown, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PropVariantClear};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows::core::{HSTRING, Interface};

use crate::{ComApartmentGuard, DecodedAudioPcm, DecodedVideoFrameBgra, DecodedVideoNote};

struct MfScopeGuard {
    _com: ComApartmentGuard<fn() -> u32, fn()>,
    started: bool,
}

fn current_tid() -> u32 {
    unsafe { GetCurrentThreadId() }
}

fn com_uninit() {
    unsafe { CoUninitialize() };
}

impl MfScopeGuard {
    fn enter() -> Result<Self, String> {
        let com = ComApartmentGuard::init_with(
            || unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).0 },
            current_tid as fn() -> u32,
            com_uninit as fn(),
        )?;
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
            .map_err(|e| format!("MFStartup failed: {e}"))?;
        Ok(Self {
            _com: com,
            started: true,
        })
    }
}

impl Drop for MfScopeGuard {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = MFShutdown();
            }
            self.started = false;
        }
    }
}

struct MediaBufferLock<'a> {
    buf: &'a IMFMediaBuffer,
    slice: &'a [u8],
}

impl<'a> MediaBufferLock<'a> {
    fn lock(buf: &'a IMFMediaBuffer) -> Result<Self, String> {
        let mut ptr_raw: *mut u8 = ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe {
            buf.Lock(&mut ptr_raw, None, Some(&mut cur_len))
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
        }
        let slice = if ptr_raw.is_null() || cur_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(ptr_raw, cur_len as usize) }
        };
        Ok(Self { buf, slice })
    }
}

impl Drop for MediaBufferLock<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.buf.Unlock();
        }
    }
}

fn infer_origin_and_mime(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
    prefer_video: bool,
) -> (&'static str, &'static str) {
    let lower_hint = file_hint.trim().to_ascii_lowercase();
    let clean_hint = lower_hint.split(['?', '#']).next().unwrap_or("");
    let lower_mime = mime_hint
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return ("media.wav", "audio/wav");
    }
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        if &bytes[8..12] == b"qt  "
            || clean_hint.ends_with(".mov")
            || lower_mime == "video/quicktime"
        {
            return ("media.mov", "video/quicktime");
        }
        if prefer_video || clean_hint.ends_with(".mp4") || lower_mime.starts_with("video/") {
            return ("media.mp4", "video/mp4");
        }
        return ("media.m4a", "audio/mp4");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"\x1A\x45\xDF\xA3" {
        return if prefer_video || lower_mime.starts_with("video/") {
            ("media.webm", "video/webm")
        } else {
            ("media.webm", "audio/webm")
        };
    }
    if (bytes.len() >= 3 && &bytes[..3] == b"ID3")
        || clean_hint.ends_with(".mp3")
        || lower_mime == "audio/mpeg"
    {
        return ("media.mp3", "audio/mpeg");
    }
    if clean_hint.ends_with(".aac") || lower_mime == "audio/aac" {
        return ("media.aac", "audio/aac");
    }
    if clean_hint.ends_with(".wav") || lower_mime == "audio/wav" {
        return ("media.wav", "audio/wav");
    }
    if clean_hint.ends_with(".mov") || lower_mime == "video/quicktime" {
        return ("media.mov", "video/quicktime");
    }
    if prefer_video || clean_hint.ends_with(".mp4") || lower_mime.starts_with("video/") {
        ("media.mp4", "video/mp4")
    } else {
        ("media.m4a", "audio/mp4")
    }
}

fn create_mf_byte_stream_from_bytes(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
    prefer_video: bool,
) -> Result<IMFByteStream, String> {
    if bytes.is_empty() {
        return Err("empty media payload".into());
    }
    let hglobal: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }
        .map_err(|e| format!("GlobalAlloc failed: {e}"))?;

    let locked: *mut c_void = unsafe { GlobalLock(hglobal) };
    if locked.is_null() {
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err("GlobalLock returned null".into());
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), locked as *mut u8, bytes.len());
        let _ = GlobalUnlock(hglobal);
    }

    // `fDeleteOnRelease = true` transfers HGLOBAL ownership to IStream on success.
    let istream = unsafe { CreateStreamOnHGlobal(hglobal, true) }.map_err(|e| {
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        format!("CreateStreamOnHGlobal failed: {e}")
    })?;

    let byte_stream = unsafe { MFCreateMFByteStreamOnStream(&istream) }
        .map_err(|e| format!("MFCreateMFByteStreamOnStream failed: {e}"))?;

    let (origin_name, content_type) =
        infer_origin_and_mime(bytes, file_hint, mime_hint, prefer_video);
    if let Ok(attrs) = byte_stream.cast::<IMFAttributes>() {
        let origin_h = HSTRING::from(origin_name);
        let mime_h = HSTRING::from(content_type);
        unsafe {
            let _ = attrs.SetString(&MF_BYTESTREAM_ORIGIN_NAME, &origin_h);
            let _ = attrs.SetString(&MF_BYTESTREAM_CONTENT_TYPE, &mime_h);
        }
    }
    Ok(byte_stream)
}

fn read_presentation_duration_secs(reader: &IMFSourceReader) -> Option<f32> {
    let mut pv = unsafe {
        reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()?
    };
    let hns_opt = unsafe {
        let vt = pv.Anonymous.Anonymous.vt;
        if vt == VT_UI8 {
            Some(pv.Anonymous.Anonymous.Anonymous.uhVal as f64)
        } else if vt == VT_I8 && pv.Anonymous.Anonymous.Anonymous.hVal > 0 {
            Some(pv.Anonymous.Anonymous.Anonymous.hVal as f64)
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    hns_opt.map(|hns| (hns / 10_000_000.0) as f32)
}

/// Decodes an audio file or audio track (`.m4a`, `.mp3`, `.wav`, `.mp4`, `.aac`) strictly in RAM
/// via Windows Media Foundation `IMFSourceReader` into interleaved `f32` PCM.
pub fn decode_audio_bytes_mf(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
) -> Result<DecodedAudioPcm, String> {
    let _guard = MfScopeGuard::enter()?;
    let byte_stream = create_mf_byte_stream_from_bytes(bytes, file_hint, mime_hint, false)?;
    let reader = unsafe { MFCreateSourceReaderFromByteStream(&byte_stream, None) }
        .map_err(|e| format!("MFCreateSourceReaderFromByteStream(audio) failed: {e}"))?;

    let all_streams = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
    let audio_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    unsafe {
        let _ = reader.SetStreamSelection(all_streams, false);
        reader
            .SetStreamSelection(audio_stream, true)
            .map_err(|e| format!("no audio stream in media: {e}"))?;
    }

    let req_type =
        unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
    unsafe {
        req_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .map_err(|e| format!("SetGUID audio major failed: {e}"))?;
        req_type
            .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)
            .map_err(|e| format!("SetGUID audio float failed: {e}"))?;
        reader
            .SetCurrentMediaType(audio_stream, None, &req_type)
            .map_err(|e| format!("SetCurrentMediaType(audio float) failed: {e}"))?;
    }

    let actual_type = unsafe { reader.GetCurrentMediaType(audio_stream) }
        .map_err(|e| format!("GetCurrentMediaType(audio) failed: {e}"))?;
    let mut sample_rate = unsafe {
        actual_type
            .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
            .unwrap_or(48_000)
    }
    .max(8_000);
    let mut channels = unsafe {
        actual_type
            .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
            .unwrap_or(1)
    }
    .clamp(1, 8) as u16;

    // Bound memory cleanly at ~6 minutes of audio.
    let max_samples = (sample_rate as usize)
        .saturating_mul(usize::from(channels))
        .saturating_mul(360);
    let mut samples_f32: Vec<f32> = Vec::new();
    let header_duration = read_presentation_duration_secs(&reader);

    loop {
        let mut flags: u32 = 0;
        let mut timestamp_hns: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;
        unsafe {
            reader
                .ReadSample(
                    audio_stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample_opt),
                )
                .map_err(|e| format!("ReadSample(audio) failed: {e}"))?;
        }
        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
            && let Ok(cur_mt) = unsafe { reader.GetCurrentMediaType(audio_stream) }
        {
            sample_rate = unsafe {
                cur_mt
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .unwrap_or(sample_rate)
            }
            .max(8_000);
            channels = unsafe {
                cur_mt
                    .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                    .unwrap_or(u32::from(channels))
            }
            .clamp(1, 8) as u16;
        }
        if let Some(sample) = sample_opt {
            let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| format!("ConvertToContiguousBuffer(audio) failed: {e}"))?;
            let lock = MediaBufferLock::lock(&buffer)?;
            for &chunk in lock.slice.as_chunks::<4>().0 {
                if samples_f32.len() >= max_samples {
                    break;
                }
                let val = f32::from_le_bytes(chunk);
                samples_f32.push(if val.is_finite() {
                    val.clamp(-1.5, 1.5)
                } else {
                    0.0
                });
            }
        }
        if samples_f32.len() >= max_samples
            || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0
        {
            break;
        }
    }

    if samples_f32.is_empty() {
        return Err("MediaFoundation decoded 0 audio samples".into());
    }

    let computed_dur = (samples_f32.len() as f32) / (sample_rate as f32 * f32::from(channels));
    let duration_sec = header_duration
        .filter(|d| d.is_finite() && *d > 0.05)
        .unwrap_or(computed_dur)
        .max(computed_dur.min(0.1));

    Ok(DecodedAudioPcm {
        sample_rate,
        channels,
        samples_f32,
        duration_sec,
    })
}

/// Probes duration in whole seconds cleanly via MediaFoundation presentation attributes.
pub fn probe_media_duration_secs_mf(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
) -> Option<u32> {
    let _guard = MfScopeGuard::enter().ok()?;
    let byte_stream = create_mf_byte_stream_from_bytes(bytes, file_hint, mime_hint, true).ok()?;
    let reader = unsafe { MFCreateSourceReaderFromByteStream(&byte_stream, None) }.ok()?;
    let secs = read_presentation_duration_secs(&reader)?;
    Some(secs.round().clamp(1.0, 300.0) as u32)
}

fn copy_crop_resize_rgb32_to_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: i32,
    out_dim: u32,
) -> Option<Vec<u8>> {
    if src_w == 0 || src_h == 0 || out_dim == 0 || stride == 0 {
        return None;
    }
    let abs_stride = stride.unsigned_abs() as usize;
    let min_row_bytes = (src_w as usize).checked_mul(4)?;
    if abs_stride < min_row_bytes {
        return None;
    }
    let needed = abs_stride.checked_mul(src_h as usize)?;
    if src.len() < needed {
        return None;
    }

    let crop = src_w.min(src_h);
    let x0 = (src_w - crop) / 2;
    let y0 = (src_h - crop) / 2;
    let mut dst = vec![0u8; (out_dim as usize) * (out_dim as usize) * 4];

    for dy in 0..out_dim {
        let sy = y0 + (dy * crop) / out_dim;
        let mem_row = if stride < 0 {
            (src_h - 1 - sy) as usize
        } else {
            sy as usize
        };
        let row_off = mem_row * abs_stride;
        for dx in 0..out_dim {
            let sx = x0 + (dx * crop) / out_dim;
            let src_off = row_off + (sx as usize) * 4;
            let dst_off = ((dy * out_dim + dx) as usize) * 4;
            dst[dst_off] = src[src_off];
            dst[dst_off + 1] = src[src_off + 1];
            dst[dst_off + 2] = src[src_off + 2];
            // Force opaque alpha: MFVideoFormat_RGB32 frequently leaves byte 3 as 0x00!
            dst[dst_off + 3] = 0xFF;
        }
    }
    Some(dst)
}

/// Decodes a circular video note (`.mp4` / `.mov`) strictly in RAM via MediaFoundation
/// into center-cropped square BGRA frames (`out_dim x out_dim`) plus optional audio track.
pub fn decode_video_note_bytes_mf(
    bytes: &[u8],
    file_hint: &str,
    mime_hint: Option<&str>,
    target_dim: u32,
    max_fps: u32,
) -> Result<DecodedVideoNote, String> {
    let audio_res = decode_audio_bytes_mf(bytes, file_hint, mime_hint).ok();

    let _guard = MfScopeGuard::enter()?;
    let byte_stream = create_mf_byte_stream_from_bytes(bytes, file_hint, mime_hint, true)?;

    let mut attrs: Option<windows::Win32::Media::MediaFoundation::IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, 1) }
        .map_err(|e| format!("MFCreateAttributes failed: {e}"))?;
    if let Some(ref a) = attrs {
        unsafe {
            let _ = a.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        }
    }

    let reader = unsafe { MFCreateSourceReaderFromByteStream(&byte_stream, attrs.as_ref()) }
        .map_err(|e| format!("MFCreateSourceReaderFromByteStream(video) failed: {e}"))?;

    let all_streams = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    unsafe {
        let _ = reader.SetStreamSelection(all_streams, false);
        reader
            .SetStreamSelection(video_stream, true)
            .map_err(|e| format!("no video stream in media: {e}"))?;
    }

    let req_type =
        unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
    unsafe {
        req_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID video major failed: {e}"))?;
        req_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("SetGUID RGB32 failed: {e}"))?;
        reader
            .SetCurrentMediaType(video_stream, None, &req_type)
            .map_err(|e| format!("SetCurrentMediaType(RGB32) failed: {e}"))?;
    }

    let mut actual_type = unsafe { reader.GetCurrentMediaType(video_stream) }
        .map_err(|e| format!("GetCurrentMediaType(video) failed: {e}"))?;
    let mut packed_size = unsafe { actual_type.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| format!("GetUINT64(MF_MT_FRAME_SIZE) failed: {e}"))?;
    let mut src_w = (packed_size >> 32) as u32;
    let mut src_h = (packed_size & 0xFFFF_FFFF) as u32;
    let mut stride = unsafe { actual_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|u| u as i32)
        .unwrap_or_else(|_| (src_w * 4) as i32);
    if stride == 0 {
        stride = (src_w * 4) as i32;
    }

    let header_duration = read_presentation_duration_secs(&reader);
    let min_step_ms = 1000 / max_fps.clamp(1, 30);
    const MAX_VIDEO_FRAMES: usize = 720;
    const MAX_DURATION_MS: u32 = 65_000;

    let mut frames: Vec<DecodedVideoFrameBgra> = Vec::new();
    let mut last_kept_ms: Option<u32> = None;
    let mut out_dim = src_w.min(src_h).min(target_dim).max(16);

    loop {
        let mut flags: u32 = 0;
        let mut timestamp_hns: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;
        unsafe {
            reader
                .ReadSample(
                    video_stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample_opt),
                )
                .map_err(|e| format!("ReadSample(video) failed: {e}"))?;
        }

        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
            && let Ok(new_mt) = unsafe { reader.GetCurrentMediaType(video_stream) }
        {
            actual_type = new_mt;
            if let Ok(sz) = unsafe { actual_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
                packed_size = sz;
                src_w = (packed_size >> 32) as u32;
                src_h = (packed_size & 0xFFFF_FFFF) as u32;
                if src_w > 0 && src_h > 0 {
                    out_dim = src_w.min(src_h).min(target_dim).max(16);
                }
            }
            stride = unsafe { actual_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|u| u as i32)
                .unwrap_or_else(|_| (src_w * 4) as i32);
            if stride == 0 {
                stride = (src_w * 4) as i32;
            }
        }

        let ts_ms = (timestamp_hns.max(0) / 10_000) as u32;
        if ts_ms > MAX_DURATION_MS {
            break;
        }

        if let Some(sample) = sample_opt {
            let should_keep = match last_kept_ms {
                None => true,
                Some(prev) => ts_ms.saturating_sub(prev) >= min_step_ms,
            };
            if should_keep {
                let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                    .map_err(|e| format!("ConvertToContiguousBuffer(video) failed: {e}"))?;
                let lock = MediaBufferLock::lock(&buffer)?;
                if let Some(bgra) =
                    copy_crop_resize_rgb32_to_bgra(lock.slice, src_w, src_h, stride, out_dim)
                {
                    frames.push(DecodedVideoFrameBgra {
                        timestamp_ms: ts_ms,
                        width: out_dim,
                        height: out_dim,
                        bgra,
                    });
                    last_kept_ms = Some(ts_ms);
                }
            }
        }

        if frames.len() >= MAX_VIDEO_FRAMES
            || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0
        {
            break;
        }
    }

    if frames.is_empty() {
        return Err("MediaFoundation decoded 0 video frames".into());
    }

    let last_frame_sec = frames
        .last()
        .map(|f| (f.timestamp_ms as f32) / 1000.0 + 0.08)
        .unwrap_or(1.0);
    let audio_dur = audio_res.as_ref().map(|a| a.duration_sec).unwrap_or(0.0);
    let duration_sec = header_duration
        .filter(|d| d.is_finite() && *d > 0.1)
        .unwrap_or_else(|| last_frame_sec.max(audio_dur))
        .max(0.1);

    Ok(DecodedVideoNote {
        width: out_dim,
        height: out_dim,
        duration_sec,
        frames,
        audio: audio_res,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_wav_24k_mono(duration_secs: f32) -> Vec<u8> {
        let rate: u32 = 24_000;
        let frames = (rate as f32 * duration_secs).round() as usize;
        let data_bytes = (frames * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let phase = (i as f32) * 440.0 * std::f32::consts::TAU / (rate as f32);
            let sample = (phase.sin() * 0.4 * 32_767.0) as i16;
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn mf_in_memory_decodes_synthetic_wav_pcm() {
        let wav = synthetic_wav_24k_mono(0.25);
        let decoded = decode_audio_bytes_mf(&wav, "voice_1s_test.wav", Some("audio/wav"))
            .expect("MediaFoundation WAV in-memory decode must succeed");
        assert_eq!(decoded.sample_rate, 24_000);
        assert_eq!(decoded.channels, 1);
        assert!(decoded.samples_f32.len() >= 5_800);
        assert!((decoded.duration_sec - 0.25).abs() < 0.05);
        let peak = decoded
            .samples_f32
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak > 0.2 && peak <= 0.6,
            "unexpected peak amplitude={peak}"
        );
    }

    #[test]
    fn infers_mp4_vs_m4a_magic_hints() {
        let ftyp_header = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00";
        assert_eq!(
            infer_origin_and_mime(ftyp_header, "voice_5s.m4a", Some("audio/mp4"), false),
            ("media.m4a", "audio/mp4")
        );
        assert_eq!(
            infer_origin_and_mime(ftyp_header, "videonote_3s.mp4", Some("video/mp4"), true),
            ("media.mp4", "video/mp4")
        );
        let qt_header = b"\x00\x00\x00\x14ftypqt  \x20\x05\x03\x00";
        assert_eq!(
            infer_origin_and_mime(qt_header, "videonote_3s.mov", Some("video/quicktime"), true),
            ("media.mov", "video/quicktime")
        );
    }
}
