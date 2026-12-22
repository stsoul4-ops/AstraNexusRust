use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, E_INVALIDARG, E_POINTER};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFByteStream,
    IMFByteStream_Impl, IMFMediaBuffer, IMFMediaSource, IMFMediaType, IMFSample, IMFSinkWriter,
    IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_AUDCAP_ENDPOINT_ID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_AUDCAP_GUID, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FIXED_SIZE_SAMPLES, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SINK_WRITER_DISABLE_THROTTLING,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READERF_STREAMTICK, MF_TRANSCODE_CONTAINERTYPE, MF_VERSION,
    MFAudioFormat_AAC, MFAudioFormat_Float, MFAudioFormat_PCM, MFBYTESTREAM_IS_READABLE,
    MFBYTESTREAM_IS_SEEKABLE, MFBYTESTREAM_IS_WRITABLE, MFBYTESTREAM_SEEK_ORIGIN,
    MFCreateAsyncResult, MFCreateAttributes, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateSinkWriterFromURL, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFInvokeCallback, MFMediaType_Audio, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFTranscodeContainerType_MPEG4, MFVideoFormat_H264,
    MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_RGB32, MFVideoFormat_YUY2,
    MFVideoInterlace_Progressive, eAVEncH264VProfile, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_Main, msoBegin, msoCurrent,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::core::{GUID, HSTRING, Interface, PWSTR};

use crate::{
    CAMERA_STREAM_FPS, CAMERA_STREAM_MAX_FPS, CAMERA_STREAM_MAX_HEIGHT, CAMERA_STREAM_MAX_WIDTH,
    CAMERA_STREAM_MIN_FPS, CameraDeviceInfo, CameraNativeFormatCandidate, CameraStreamConfig,
    CameraStreamNegotiatedMode, CapturedVideoFrame, ComApartmentGuard, EncodedVideoNoteMp4,
    FrameSenderSlot, HNS_PER_SEC, MonotonicStreamTimestamp, VIDEO_NOTE_AUDIO_RATE,
    VideoNoteCaptureConfig, audio_frames_duration_hns, bgra_to_nv12_bt601,
    camera_capture_pacing_interval, close_frame_tx_slot, compute_camera_stream_dimensions,
    crop_resize_rgb32_square_bgra, downmix_and_resample_to_mono_i16, new_frame_tx_slot,
    normalize_rgb32_to_bgra, round_fps_ratio, score_camera_stream_format, try_send_frame_on_slot,
};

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

struct MtaSourceHandle(IMFMediaSource);

// SAFETY: All MediaFoundation worker threads enter COM MTA (`COINIT_MULTITHREADED`).
// This handle is used strictly to invoke `IMFMediaSource::Shutdown()` as an emergency
// unblock if a camera/audio driver hangs inside `IMFSourceReader::ReadSample`.
unsafe impl Send for MtaSourceHandle {}
unsafe impl Sync for MtaSourceHandle {}

type AbortSourceSlot = Arc<Mutex<Option<MtaSourceHandle>>>;

struct BufferLock<'a> {
    buf: &'a IMFMediaBuffer,
    slice: &'a [u8],
}

impl<'a> BufferLock<'a> {
    fn lock(buf: &'a IMFMediaBuffer) -> Result<Self, String> {
        let mut raw: *mut u8 = ptr::null_mut();
        let mut cur_len: u32 = 0;
        unsafe {
            buf.Lock(&mut raw, None, Some(&mut cur_len))
                .map_err(|e| format!("IMFMediaBuffer::Lock failed: {e}"))?;
        }
        let slice = if raw.is_null() || cur_len == 0 {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(raw, cur_len as usize) }
        };
        Ok(Self { buf, slice })
    }
}

impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.buf.Unlock();
        }
    }
}

#[inline]
fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

const MF_E_VIDEO_DEVICE_LOCKED_HR: i32 = 0xC00D_ABE0_u32 as i32;
const MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED_HR: i32 = 0xC00D_3EA2_u32 as i32;
const ERROR_SHARING_VIOLATION_HR: i32 = 0x8007_0020_u32 as i32;
const ERROR_BUSY_HR: i32 = 0x8007_00AA_u32 as i32;

fn format_device_access_error(kind_ru: &str, hr_code: i32, raw_err: &str) -> String {
    let raw_lower = raw_err.to_ascii_lowercase();
    if hr_code == E_ACCESSDENIED.0 || raw_lower.contains("0x80070005") {
        format!(
            "Нет доступа к {kind_ru} (проверьте параметры конфиденциальности Windows): 0x{:08X}",
            E_ACCESSDENIED.0 as u32
        )
    } else if hr_code == MF_E_VIDEO_DEVICE_LOCKED_HR
        || hr_code == ERROR_SHARING_VIOLATION_HR
        || hr_code == ERROR_BUSY_HR
        || raw_lower.contains("0xc00dabe0")
        || raw_lower.contains("0x80070020")
        || raw_lower.contains("0x800700aa")
    {
        format!(
            "Доступ к {kind_ru} заблокирован: устройство занято другим приложением (0x{:08X})",
            hr_code as u32
        )
    } else if hr_code == MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED_HR
        || raw_lower.contains("0xc00d3ea2")
    {
        format!(
            "Устройство ({kind_ru}) было отключено или перезапущено (0x{:08X})",
            hr_code as u32
        )
    } else {
        format!("Ошибка инициализации {kind_ru} ({raw_err})")
    }
}

fn enum_mf_activates(source_type_guid: &GUID) -> Result<Vec<IMFActivate>, windows::core::Error> {
    let mut attrs = None;
    unsafe { MFCreateAttributes(&mut attrs, 1)? };
    let Some(attrs) = attrs else {
        return Ok(Vec::new());
    };
    unsafe {
        attrs.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, source_type_guid)?;
    }

    let mut raw_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;
    let enum_res = unsafe { MFEnumDeviceSources(&attrs, &mut raw_ptr, &mut count) };
    if let Err(err) = enum_res {
        if !raw_ptr.is_null() {
            unsafe { CoTaskMemFree(Some(raw_ptr as *const c_void)) };
        }
        return Err(err);
    }

    let mut out = Vec::new();
    if !raw_ptr.is_null() {
        if count > 0 {
            let slice = unsafe { std::slice::from_raw_parts_mut(raw_ptr, count as usize) };
            out.reserve(count as usize);
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    out.push(act);
                }
            }
        }
        unsafe { CoTaskMemFree(Some(raw_ptr as *const c_void)) };
    }
    Ok(out)
}

fn read_activate_string(act: &IMFActivate, key: &GUID) -> Option<String> {
    let mut pwstr = PWSTR::null();
    let mut _len: u32 = 0;
    let res = unsafe { act.GetAllocatedString(key, &mut pwstr, &mut _len) };
    if pwstr.is_null() {
        return None;
    }
    let text = if res.is_ok() {
        unsafe { pwstr.to_string() }
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    text
}

/// Enumerates video capture devices (webcams) via Windows Media Foundation `MFEnumDeviceSources`.
pub fn list_camera_devices_mf() -> Result<Vec<CameraDeviceInfo>, String> {
    let _guard = MfScopeGuard::enter()?;
    let activates = enum_mf_activates(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
        .map_err(|e| format_device_access_error("веб-камере", e.code().0, &e.to_string()))?;

    let mut cameras = Vec::with_capacity(activates.len());
    for (idx, act) in activates.iter().enumerate() {
        let name = read_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
            .unwrap_or_else(|| format!("Веб-камера {}", idx + 1));
        let id = read_activate_string(
            act,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        )
        .unwrap_or_else(|| format!("cam_{idx}"));
        cameras.push(CameraDeviceInfo { id, name });
    }
    Ok(cameras)
}

fn select_camera_activate_checked(
    activates: &[IMFActivate],
    selected_camera_id: Option<&str>,
    allow_fallback: bool,
) -> Result<IMFActivate, String> {
    if selected_camera_id
        .map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("none"))
    {
        return Err("Видеокамера отключена в настройках".into());
    }
    if activates.is_empty() {
        return Err(
            "Веб-камера не найдена. Подключите камеру и проверьте настройки Windows.".into(),
        );
    }
    if let Some(target) = selected_camera_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(idx_str) = target.strip_prefix("cam_")
            && let Ok(idx) = idx_str.parse::<usize>()
            && let Some(act) = activates.get(idx)
        {
            return Ok(act.clone());
        }
        let target_lower = target.to_ascii_lowercase();
        for act in activates {
            let sym = read_activate_string(
                act,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
            );
            let name = read_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
            if sym
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(target))
                || name.as_deref().is_some_and(|n| {
                    n.eq_ignore_ascii_case(target) || n.to_ascii_lowercase().contains(&target_lower)
                })
            {
                return Ok(act.clone());
            }
        }
        if !allow_fallback {
            return Err("Выбранная веб-камера не найдена или отключена".into());
        }
    }
    Ok(activates[0].clone())
}

#[cfg_attr(not(test), allow(dead_code))]
fn select_camera_activate(
    activates: &[IMFActivate],
    selected_camera_id: Option<&str>,
) -> Result<IMFActivate, String> {
    select_camera_activate_checked(activates, selected_camera_id, true)
}

fn select_mic_activate(
    activates: &[IMFActivate],
    selected_input_id: Option<&str>,
) -> Result<IMFActivate, String> {
    if activates.is_empty() {
        return Err("Микрофон не найден. Проверьте подключение микрофона в Windows.".into());
    }
    if let Some(target) = selected_input_id.map(str::trim).filter(|s| !s.is_empty()) {
        let target_lower = target.to_ascii_lowercase();
        for act in activates {
            let endpoint =
                read_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_AUDCAP_ENDPOINT_ID);
            let name = read_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
            if endpoint
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(target))
                || name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
            {
                return Ok(act.clone());
            }
        }
        for act in activates {
            if let Some(name) = read_activate_string(act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME) {
                let n_lower = name.to_ascii_lowercase();
                if n_lower.contains(&target_lower) || target_lower.contains(&n_lower) {
                    return Ok(act.clone());
                }
            }
        }
    }
    Ok(activates[0].clone())
}

fn subtype_preference_bonus(subtype: GUID) -> i32 {
    if subtype == MFVideoFormat_NV12 {
        40
    } else if subtype == MFVideoFormat_YUY2 {
        35
    } else if subtype == MFVideoFormat_RGB32 {
        30
    } else if subtype == MFVideoFormat_MJPG {
        25
    } else {
        10
    }
}

fn read_media_type_fps(mt: &IMFMediaType) -> u32 {
    unsafe { mt.GetUINT64(&MF_MT_FRAME_RATE).ok() }
        .map(|packed| {
            let num = (packed >> 32) as u32;
            let den = (packed & 0xFFFF_FFFF) as u32;
            round_fps_ratio(num, den)
        })
        .unwrap_or(0)
}

fn score_native_camera_format(
    mt: &IMFMediaType,
    target_dim: u32,
    target_fps: u32,
) -> Option<(i32, u32, u32)> {
    let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE).ok()? };
    let subtype_bonus = subtype_preference_bonus(subtype);

    let packed_sz = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).ok()? };
    let w = (packed_sz >> 32) as u32;
    let h = (packed_sz & 0xFFFF_FFFF) as u32;
    let min_dim = w.min(h);
    if min_dim == 0 || w > 1920 || h > 1200 {
        return None;
    }

    let fps = read_media_type_fps(mt);

    let res_score = if min_dim >= target_dim {
        // Prefer lowest resolution that is >= target_dim (e.g. 640x480 over 1920x1080)
        1_000 - ((min_dim - target_dim) as i32).min(700)
    } else {
        (min_dim as i32) * 2
    };
    let fps_score = if fps >= target_fps {
        200 - ((fps - target_fps) as i32).min(100)
    } else {
        (fps as i32) * 5
    };
    Some((res_score + fps_score + subtype_bonus, w, h))
}

fn score_landscape_camera_format(
    mt: &IMFMediaType,
    max_w: u32,
    max_h: u32,
    target_fps: u32,
) -> Option<(i32, u32, u32)> {
    let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE).ok()? };
    let subtype_bonus = subtype_preference_bonus(subtype);

    let packed_sz = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).ok()? };
    let w = (packed_sz >> 32) as u32;
    let h = (packed_sz & 0xFFFF_FFFF) as u32;
    let fps = read_media_type_fps(mt);
    let score = score_camera_stream_format(
        CameraNativeFormatCandidate {
            width: w,
            height: h,
            fps,
            subtype_bonus,
        },
        max_w,
        max_h,
        target_fps,
    )?;
    Some((score, w, h))
}

const MAX_VIDEO_NOTE_RAM_BYTES: usize = 64 * 1024 * 1024;
const ASYNC_TRANSFER_BYTES_KEY: GUID = GUID::from_u128(0x9b68_4e91_51da_4c2a_8e58_2f11_7a6b_0901);

#[derive(Default)]
struct RamStreamBuffer {
    data: Vec<u8>,
    pos: usize,
    closed: bool,
}

#[windows_core::implement(IMFByteStream)]
struct InMemoryMfByteStream {
    inner: Arc<Mutex<RamStreamBuffer>>,
}

impl InMemoryMfByteStream {
    fn new_pair() -> (IMFByteStream, Arc<Mutex<RamStreamBuffer>>) {
        let shared = Arc::new(Mutex::new(RamStreamBuffer {
            data: Vec::with_capacity(256 * 1024),
            pos: 0,
            closed: false,
        }));
        let bs: IMFByteStream = Self {
            inner: Arc::clone(&shared),
        }
        .into();
        (bs, shared)
    }

    fn read_slice(&self, pb: *mut u8, cb: u32) -> windows_core::Result<u32> {
        if cb == 0 {
            return Ok(0);
        }
        if pb.is_null() {
            return Err(windows_core::Error::from(E_POINTER));
        }
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        let avail = guard.data.len().saturating_sub(guard.pos);
        let to_copy = avail.min(cb as usize);
        if to_copy > 0 {
            let dst = unsafe { std::slice::from_raw_parts_mut(pb, to_copy) };
            let src = &guard.data[guard.pos..guard.pos + to_copy];
            dst.copy_from_slice(src);
            guard.pos += to_copy;
        }
        Ok(to_copy as u32)
    }

    fn write_slice(&self, pb: *const u8, cb: u32) -> windows_core::Result<u32> {
        if cb == 0 {
            return Ok(0);
        }
        if pb.is_null() {
            return Err(windows_core::Error::from(E_POINTER));
        }
        let cb_usize = cb as usize;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        let end_pos = guard
            .pos
            .checked_add(cb_usize)
            .filter(|&end| end <= MAX_VIDEO_NOTE_RAM_BYTES)
            .ok_or_else(|| windows_core::Error::from(E_INVALIDARG))?;
        if end_pos > guard.data.len() {
            guard.data.resize(end_pos, 0);
        }
        let src = unsafe { std::slice::from_raw_parts(pb, cb_usize) };
        let start = guard.pos;
        guard.data[start..end_pos].copy_from_slice(src);
        guard.pos = end_pos;
        Ok(cb)
    }

    fn complete_async_transfer(
        transferred: u32,
        pcallback: windows_core::Ref<'_, IMFAsyncCallback>,
        punkstate: windows_core::Ref<'_, windows_core::IUnknown>,
    ) -> windows_core::Result<()> {
        let cb = pcallback.ok()?;
        let mut attrs_opt = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 1)? };
        let attrs = attrs_opt.ok_or_else(|| windows_core::Error::from(E_FAIL))?;
        unsafe { attrs.SetUINT32(&ASYNC_TRANSFER_BYTES_KEY, transferred)? };
        let attrs_unk: windows_core::IUnknown = attrs.cast()?;
        let async_res = unsafe { MFCreateAsyncResult(Some(&attrs_unk), cb, punkstate.as_ref())? };
        unsafe {
            async_res.SetStatus(windows_core::HRESULT(0))?;
            MFInvokeCallback(&async_res)?;
        }
        Ok(())
    }

    fn extract_async_transfer(
        presult: windows_core::Ref<'_, IMFAsyncResult>,
    ) -> windows_core::Result<u32> {
        let res = presult.ok()?;
        unsafe {
            res.GetStatus()?;
            let obj = res.GetObject()?;
            let attrs: IMFAttributes = obj.cast()?;
            attrs.GetUINT32(&ASYNC_TRANSFER_BYTES_KEY)
        }
    }
}

impl IMFByteStream_Impl for InMemoryMfByteStream_Impl {
    fn GetCapabilities(&self) -> windows_core::Result<u32> {
        Ok(MFBYTESTREAM_IS_READABLE | MFBYTESTREAM_IS_WRITABLE | MFBYTESTREAM_IS_SEEKABLE)
    }

    fn GetLength(&self) -> windows_core::Result<u64> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        Ok(guard.data.len() as u64)
    }

    fn SetLength(&self, qwlength: u64) -> windows_core::Result<()> {
        let new_len = usize::try_from(qwlength)
            .ok()
            .filter(|&n| n <= MAX_VIDEO_NOTE_RAM_BYTES)
            .ok_or_else(|| windows_core::Error::from(E_INVALIDARG))?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        guard.data.resize(new_len, 0);
        Ok(())
    }

    fn GetCurrentPosition(&self) -> windows_core::Result<u64> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        Ok(guard.pos as u64)
    }

    fn SetCurrentPosition(&self, qwposition: u64) -> windows_core::Result<()> {
        let new_pos = usize::try_from(qwposition)
            .ok()
            .filter(|&n| n <= MAX_VIDEO_NOTE_RAM_BYTES)
            .ok_or_else(|| windows_core::Error::from(E_INVALIDARG))?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        guard.pos = new_pos;
        Ok(())
    }

    fn IsEndOfStream(&self) -> windows_core::Result<windows_core::BOOL> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        Ok(windows_core::BOOL::from(guard.pos >= guard.data.len()))
    }

    fn Read(&self, pb: *mut u8, cb: u32, pcbread: *mut u32) -> windows_core::Result<()> {
        if pcbread.is_null() {
            return Err(windows_core::Error::from(E_POINTER));
        }
        let read_n = self.read_slice(pb, cb)?;
        unsafe { *pcbread = read_n };
        Ok(())
    }

    fn BeginRead(
        &self,
        pb: *mut u8,
        cb: u32,
        pcallback: windows_core::Ref<'_, IMFAsyncCallback>,
        punkstate: windows_core::Ref<'_, windows_core::IUnknown>,
    ) -> windows_core::Result<()> {
        let read_n = self.read_slice(pb, cb)?;
        InMemoryMfByteStream::complete_async_transfer(read_n, pcallback, punkstate)
    }

    fn EndRead(&self, presult: windows_core::Ref<'_, IMFAsyncResult>) -> windows_core::Result<u32> {
        InMemoryMfByteStream::extract_async_transfer(presult)
    }

    fn Write(&self, pb: *const u8, cb: u32) -> windows_core::Result<u32> {
        self.write_slice(pb, cb)
    }

    fn BeginWrite(
        &self,
        pb: *const u8,
        cb: u32,
        pcallback: windows_core::Ref<'_, IMFAsyncCallback>,
        punkstate: windows_core::Ref<'_, windows_core::IUnknown>,
    ) -> windows_core::Result<()> {
        let written_n = self.write_slice(pb, cb)?;
        InMemoryMfByteStream::complete_async_transfer(written_n, pcallback, punkstate)
    }

    fn EndWrite(
        &self,
        presult: windows_core::Ref<'_, IMFAsyncResult>,
    ) -> windows_core::Result<u32> {
        InMemoryMfByteStream::extract_async_transfer(presult)
    }

    fn Seek(
        &self,
        seekorigin: MFBYTESTREAM_SEEK_ORIGIN,
        llseekoffset: i64,
        _dwseekflags: u32,
    ) -> windows_core::Result<u64> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| windows_core::Error::from(E_FAIL))?;
        let base = if seekorigin == msoBegin {
            0i128
        } else if seekorigin == msoCurrent {
            guard.pos as i128
        } else {
            return Err(windows_core::Error::from(E_INVALIDARG));
        };
        let next = base + i128::from(llseekoffset);
        if next < 0 || next > MAX_VIDEO_NOTE_RAM_BYTES as i128 {
            return Err(windows_core::Error::from(E_INVALIDARG));
        }
        guard.pos = next as usize;
        Ok(guard.pos as u64)
    }

    fn Flush(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn Close(&self) -> windows_core::Result<()> {
        // Keep buffered MP4 bytes intact so `finalize_into_vec` can read them after `Finalize()`.
        if let Ok(mut guard) = self.inner.lock() {
            guard.closed = true;
        }
        Ok(())
    }
}

struct MfMp4SinkSession {
    ram_buffer: Arc<Mutex<RamStreamBuffer>>,
    _byte_stream: IMFByteStream,
    writer: IMFSinkWriter,
    video_stream_index: u32,
    audio_stream_index: u32,
}

impl MfMp4SinkSession {
    fn create_with_profile(
        encode_dim: u32,
        fps: u32,
        video_bitrate_bps: u32,
        audio_rate: u32,
        allow_hw: bool,
        profile: eAVEncH264VProfile,
        aac_bytes_per_sec: u32,
    ) -> Result<Self, String> {
        let (byte_stream, ram_buffer) = InMemoryMfByteStream::new_pair();

        let mut writer_attrs_opt = None;
        unsafe { MFCreateAttributes(&mut writer_attrs_opt, 3) }
            .map_err(|e| format!("MFCreateAttributes(sink) failed: {e}"))?;
        let writer_attrs = writer_attrs_opt.ok_or_else(|| "Sink attributes null".to_string())?;
        unsafe {
            writer_attrs
                .SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)
                .map_err(|e| format!("SetGUID(MF_TRANSCODE_CONTAINERTYPE) failed: {e}"))?;
            writer_attrs
                .SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)
                .map_err(|e| format!("SetUINT32(DISABLE_THROTTLING) failed: {e}"))?;
            if allow_hw {
                let _ = writer_attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
            }
        }

        let url_h = HSTRING::from("videonote.mp4");
        let writer =
            unsafe { MFCreateSinkWriterFromURL(&url_h, &byte_stream, Some(&writer_attrs)) }
                .map_err(|e| format!("MFCreateSinkWriterFromURL failed: {e}"))?;

        let frame_size = pack_u32_pair(encode_dim, encode_dim);
        let frame_rate = pack_u32_pair(fps, 1);
        let par = pack_u32_pair(1, 1);

        let video_out = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(video_out) failed: {e}"))?;
        unsafe {
            video_out
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(video_out major) failed: {e}"))?;
            video_out
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("SetGUID(H264) failed: {e}"))?;
            video_out
                .SetUINT32(&MF_MT_AVG_BITRATE, video_bitrate_bps)
                .map_err(|e| format!("SetUINT32(video bitrate) failed: {e}"))?;
            video_out
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32(interlace) failed: {e}"))?;
            video_out
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(|e| format!("SetUINT64(video_out frame_size) failed: {e}"))?;
            video_out
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(|e| format!("SetUINT64(video_out frame_rate) failed: {e}"))?;
            video_out
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
                .map_err(|e| format!("SetUINT64(video_out par) failed: {e}"))?;
            let _ = video_out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32);
        }
        let video_stream_index = unsafe { writer.AddStream(&video_out) }
            .map_err(|e| format!("SinkWriter::AddStream(H264) failed: {e}"))?;

        let video_in = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(video_in) failed: {e}"))?;
        let nv12_sample_size = (encode_dim * encode_dim * 3) / 2;
        unsafe {
            video_in
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(video_in major) failed: {e}"))?;
            video_in
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| format!("SetGUID(NV12) failed: {e}"))?;
            video_in
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32(video_in interlace) failed: {e}"))?;
            video_in
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(|e| format!("SetUINT64(video_in frame_size) failed: {e}"))?;
            video_in
                .SetUINT64(&MF_MT_FRAME_RATE, frame_rate)
                .map_err(|e| format!("SetUINT64(video_in frame_rate) failed: {e}"))?;
            video_in
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par)
                .map_err(|e| format!("SetUINT64(video_in par) failed: {e}"))?;
            video_in
                .SetUINT32(&MF_MT_DEFAULT_STRIDE, encode_dim)
                .map_err(|e| format!("SetUINT32(NV12 stride) failed: {e}"))?;
            video_in
                .SetUINT32(&MF_MT_SAMPLE_SIZE, nv12_sample_size)
                .map_err(|e| format!("SetUINT32(NV12 sample_size) failed: {e}"))?;
            video_in
                .SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)
                .map_err(|e| format!("SetUINT32(fixed_size) failed: {e}"))?;
            video_in
                .SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
                .map_err(|e| format!("SetUINT32(all_independent) failed: {e}"))?;
            writer
                .SetInputMediaType(video_stream_index, &video_in, None)
                .map_err(|e| format!("SetInputMediaType(NV12) failed: {e}"))?;
        }

        let audio_out = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(audio_out) failed: {e}"))?;
        unsafe {
            audio_out
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(audio_out major) failed: {e}"))?;
            audio_out
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .map_err(|e| format!("SetGUID(AAC) failed: {e}"))?;
            audio_out
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio_rate)
                .map_err(|e| format!("SetUINT32(AAC rate) failed: {e}"))?;
            audio_out
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)
                .map_err(|e| format!("SetUINT32(AAC channels) failed: {e}"))?;
            audio_out
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(AAC bits) failed: {e}"))?;
            audio_out
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, aac_bytes_per_sec)
                .map_err(|e| format!("SetUINT32(AAC bitrate) failed: {e}"))?;
            audio_out
                .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                .map_err(|e| format!("SetUINT32(AAC payload_type=0) failed: {e}"))?;
            let _ = audio_out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29);
        }
        let audio_stream_index = unsafe { writer.AddStream(&audio_out) }
            .map_err(|e| format!("SinkWriter::AddStream(AAC) failed: {e}"))?;

        let audio_in = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(audio_in) failed: {e}"))?;
        unsafe {
            audio_in
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| format!("SetGUID(audio_in major) failed: {e}"))?;
            audio_in
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| format!("SetGUID(PCM) failed: {e}"))?;
            audio_in
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, audio_rate)
                .map_err(|e| format!("SetUINT32(PCM rate) failed: {e}"))?;
            audio_in
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 1)
                .map_err(|e| format!("SetUINT32(PCM channels) failed: {e}"))?;
            audio_in
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| format!("SetUINT32(PCM bits) failed: {e}"))?;
            audio_in
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2)
                .map_err(|e| format!("SetUINT32(PCM block_align) failed: {e}"))?;
            audio_in
                .SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, audio_rate * 2)
                .map_err(|e| format!("SetUINT32(PCM bytes_per_sec) failed: {e}"))?;
            audio_in
                .SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)
                .map_err(|e| format!("SetUINT32(PCM independent) failed: {e}"))?;
            writer
                .SetInputMediaType(audio_stream_index, &audio_in, None)
                .map_err(|e| format!("SetInputMediaType(PCM) failed: {e}"))?;
        }

        unsafe { writer.BeginWriting() }.map_err(|e| format!("BeginWriting failed: {e}"))?;

        Ok(Self {
            ram_buffer,
            _byte_stream: byte_stream,
            writer,
            video_stream_index,
            audio_stream_index,
        })
    }

    pub fn new(
        encode_dim: u32,
        fps: u32,
        video_bitrate_bps: u32,
        audio_rate: u32,
    ) -> Result<Self, String> {
        if encode_dim < 16 || (encode_dim & 1) != 0 {
            return Err(format!("invalid even encode_dim={encode_dim}"));
        }
        let mut last_err = String::new();
        for (allow_hw, profile, aac_bps) in [
            (true, eAVEncH264VProfile_Base, 16_000u32),
            (true, eAVEncH264VProfile_Main, 16_000),
            (false, eAVEncH264VProfile_Base, 16_000),
            (false, eAVEncH264VProfile_Main, 12_000),
        ] {
            match Self::create_with_profile(
                encode_dim,
                fps.clamp(12, 30),
                video_bitrate_bps.clamp(250_000, 3_000_000),
                audio_rate,
                allow_hw,
                profile,
                aac_bps,
            ) {
                Ok(session) => return Ok(session),
                Err(err) => {
                    tracing::debug!(
                        allow_hw,
                        aac_bps,
                        "MF SinkWriter attempt failed, trying fallback: {err}"
                    );
                    last_err = err;
                }
            }
        }
        Err(format!(
            "Не удалось инициализировать MediaFoundation MP4 SinkWriter (H.264/AAC): {last_err}"
        ))
    }

    fn write_bytes_sample(
        &self,
        stream_index: u32,
        payload: &[u8],
        ts_hns: i64,
        dur_hns: i64,
    ) -> Result<(), String> {
        if payload.is_empty() {
            return Ok(());
        }
        let len_u32 = u32::try_from(payload.len()).map_err(|_| "sample buffer overflow")?;
        let buffer = unsafe { MFCreateMemoryBuffer(len_u32) }
            .map_err(|e| format!("MFCreateMemoryBuffer failed: {e}"))?;
        let mut dst_ptr: *mut u8 = ptr::null_mut();
        unsafe {
            buffer
                .Lock(&mut dst_ptr, None, None)
                .map_err(|e| format!("SinkBuffer::Lock failed: {e}"))?;
        }
        if dst_ptr.is_null() {
            unsafe {
                let _ = buffer.Unlock();
            }
            return Err("SinkBuffer::Lock returned null".into());
        }
        unsafe {
            ptr::copy_nonoverlapping(payload.as_ptr(), dst_ptr, payload.len());
            let _ = buffer.Unlock();
            buffer
                .SetCurrentLength(len_u32)
                .map_err(|e| format!("SetCurrentLength failed: {e}"))?;
        }

        let sample =
            unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample failed: {e}"))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("IMFSample::AddBuffer failed: {e}"))?;
            sample
                .SetSampleTime(ts_hns.max(0))
                .map_err(|e| format!("SetSampleTime failed: {e}"))?;
            sample
                .SetSampleDuration(dur_hns.max(1))
                .map_err(|e| format!("SetSampleDuration failed: {e}"))?;
            self.writer
                .WriteSample(stream_index, &sample)
                .map_err(|e| format!("IMFSinkWriter::WriteSample failed: {e}"))?;
        }
        Ok(())
    }

    pub fn write_video_nv12(&self, nv12: &[u8], ts_hns: i64, dur_hns: i64) -> Result<(), String> {
        self.write_bytes_sample(self.video_stream_index, nv12, ts_hns, dur_hns)
    }

    pub fn write_audio_pcm16(
        &self,
        pcm_i16: &[i16],
        ts_hns: i64,
        dur_hns: i64,
    ) -> Result<(), String> {
        if pcm_i16.is_empty() {
            return Ok(());
        }
        let mut bytes = Vec::with_capacity(pcm_i16.len() * 2);
        for &s in pcm_i16 {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.write_bytes_sample(self.audio_stream_index, &bytes, ts_hns, dur_hns)
    }

    pub fn finalize_into_vec(self) -> Result<Vec<u8>, String> {
        unsafe { self.writer.Finalize() }
            .map_err(|e| format!("IMFSinkWriter::Finalize failed: {e}"))?;
        let ram_buffer = self.ram_buffer;
        let byte_stream = self._byte_stream;
        drop(self.writer);
        drop(byte_stream);

        let out = ram_buffer
            .lock()
            .map(|mut guard| std::mem::take(&mut guard.data))
            .map_err(|_| "Внутренний буфер MP4 повреждён".to_string())?;
        if out.len() < 32 {
            return Err("MediaFoundation сформировал пустой MP4-файл".into());
        }
        if &out[4..8] != b"ftyp" {
            return Err("Итоговый MP4-поток не содержит заголовок ftyp".into());
        }
        Ok(out)
    }
}

enum MuxPacket {
    Video {
        nv12: Vec<u8>,
        ts_hns: i64,
        dur_hns: i64,
    },
    Audio {
        pcm_i16: Vec<i16>,
        ts_hns: i64,
        dur_hns: i64,
    },
}

struct SharedCaptureState {
    stop_flag: AtomicBool,
    cancel_flag: AtomicBool,
    recording_active: AtomicBool,
    limit_reached: AtomicBool,
    elapsed_ms: AtomicU32,
    preview_seq: AtomicU64,
    latest_preview: Mutex<Option<CapturedVideoFrame>>,
    recording_epoch: OnceLock<Instant>,
    cam_abort: AbortSourceSlot,
    mic_abort: AbortSourceSlot,
}

/// Active MediaFoundation webcam + microphone recorder producing square MP4 (`H.264 + AAC`) bytes
/// strictly in RAM alongside mirrored square `BGRA` live preview frames.
pub struct VideoNoteCaptureSession {
    shared: Arc<SharedCaptureState>,
    cam_done_rx: Option<mpsc::Receiver<()>>,
    mic_done_rx: Option<mpsc::Receiver<()>>,
    cam_join: Option<JoinHandle<()>>,
    mic_join: Option<JoinHandle<()>>,
    mux_join: Option<JoinHandle<Result<EncodedVideoNoteMp4, String>>>,
    finished: bool,
}

struct ReaderWorkerHandle {
    done_rx: mpsc::Receiver<()>,
    join: JoinHandle<()>,
    init_rx: mpsc::Receiver<Result<(), String>>,
}

struct MuxWorkerHandle {
    join: JoinHandle<Result<EncodedVideoNoteMp4, String>>,
    init_rx: mpsc::Receiver<Result<(), String>>,
}

fn spawn_camera_worker(
    config: VideoNoteCaptureConfig,
    shared: Arc<SharedCaptureState>,
    mux_tx: mpsc::SyncSender<MuxPacket>,
) -> Result<ReaderWorkerHandle, String> {
    let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let join = std::thread::Builder::new()
        .name("astra-mf-vn-cam".into())
        .spawn(move || {
            let outcome = run_camera_loop(config, &shared, &mux_tx, &init_tx);
            if let Err(err) = outcome {
                tracing::warn!(%err, "video note camera worker exited with error");
                let _ = init_tx.send(Err(err));
            }
            let _ = done_tx.send(());
        })
        .map_err(|e| format!("Не удалось создать поток камеры: {e}"))?;
    Ok(ReaderWorkerHandle {
        done_rx,
        join,
        init_rx,
    })
}

struct OpenedMfCamera {
    source: IMFMediaSource,
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    stride: i32,
    actual_fps: u32,
}

fn read_rgb32_geometry(mt: &IMFMediaType) -> Option<(u32, u32, i32)> {
    let packed_sz = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).ok()? };
    let w = (packed_sz >> 32) as u32;
    let h = (packed_sz & 0xFFFF_FFFF) as u32;
    if w == 0 || h == 0 {
        return None;
    }
    let mut stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|u| u as i32)
        .unwrap_or_else(|_| (w * 4) as i32);
    if stride == 0 {
        stride = (w * 4) as i32;
    }
    Some((w, h, stride))
}

fn build_rgb32_media_type_from_native(
    native_mt: Option<&IMFMediaType>,
) -> Result<IMFMediaType, String> {
    let req_rgb = unsafe { MFCreateMediaType() }
        .map_err(|e| format!("MFCreateMediaType(cam RGB32) failed: {e}"))?;
    unsafe {
        req_rgb
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("SetGUID(cam video major) failed: {e}"))?;
        req_rgb
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| format!("SetGUID(cam RGB32) failed: {e}"))?;
        if let Some(mt) = native_mt {
            let frame_size = mt
                .GetUINT64(&MF_MT_FRAME_SIZE)
                .map_err(|e| format!("GetUINT64(MF_MT_FRAME_SIZE) failed: {e}"))?;
            req_rgb
                .SetUINT64(&MF_MT_FRAME_SIZE, frame_size)
                .map_err(|e| format!("SetUINT64(MF_MT_FRAME_SIZE) failed: {e}"))?;
            if let Ok(frame_rate) = mt.GetUINT64(&MF_MT_FRAME_RATE) {
                let _ = req_rgb.SetUINT64(&MF_MT_FRAME_RATE, frame_rate);
            }
            if let Ok(par) = mt.GetUINT64(&MF_MT_PIXEL_ASPECT_RATIO) {
                let _ = req_rgb.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, par);
            }
            if let Ok(interlace) = mt.GetUINT32(&MF_MT_INTERLACE_MODE) {
                let _ = req_rgb.SetUINT32(&MF_MT_INTERLACE_MODE, interlace);
            }
        }
    }
    Ok(req_rgb)
}

fn open_mf_camera_reader(
    selected_camera_id: Option<&str>,
    allow_fallback: bool,
    abort_slot: &AbortSourceSlot,
    format_scorer: impl Fn(&IMFMediaType) -> Option<(i32, u32, u32)>,
) -> Result<OpenedMfCamera, String> {
    if selected_camera_id
        .map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("none"))
    {
        return Err("Видеокамера отключена в настройках".into());
    }

    let activates = enum_mf_activates(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)
        .map_err(|e| format_device_access_error("веб-камере", e.code().0, &e.to_string()))?;
    let act = select_camera_activate_checked(&activates, selected_camera_id, allow_fallback)?;
    let source: IMFMediaSource = unsafe { act.ActivateObject() }
        .map_err(|e| format_device_access_error("веб-камере", e.code().0, &e.to_string()))?;

    if let Ok(mut guard) = abort_slot.lock() {
        *guard = Some(MtaSourceHandle(source.clone()));
    }

    let setup_res = (|| -> Result<(IMFSourceReader, u32, u32, i32, u32), String> {
        let mut attrs_opt = None;
        unsafe { MFCreateAttributes(&mut attrs_opt, 2) }
            .map_err(|e| format!("MFCreateAttributes(cam) failed: {e}"))?;
        if let Some(ref attrs) = attrs_opt {
            unsafe {
                let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
                let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
            }
        }
        let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source, attrs_opt.as_ref()) }
            .map_err(|e| format_device_access_error("веб-камере", e.code().0, &e.to_string()))?;

        let all_streams = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
        let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        unsafe {
            let _ = reader.SetStreamSelection(all_streams, false);
            reader
                .SetStreamSelection(video_stream, true)
                .map_err(|e| format!("Не удалось выбрать видеопоток камеры: {e}"))?;
        }

        let mut ranked: Vec<(i32, usize, u32, IMFMediaType)> = Vec::new();
        for idx in 0..256u32 {
            let Ok(mt) = (unsafe { reader.GetNativeMediaType(video_stream, idx) }) else {
                break;
            };
            if let Some((score, _, _)) = format_scorer(&mt) {
                let native_fps = read_media_type_fps(&mt);
                ranked.push((score, idx as usize, native_fps, mt));
            }
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

        let mut negotiated: Option<(u32, u32, i32, u32)> = None;
        for (score, idx, native_fps, mt) in ranked {
            let Ok(req_rgb) = build_rgb32_media_type_from_native(Some(&mt)) else {
                continue;
            };
            if let Err(err) = unsafe { reader.SetCurrentMediaType(video_stream, None, &req_rgb) } {
                tracing::debug!(
                    candidate_idx = idx,
                    score,
                    native_fps,
                    %err,
                    "Camera RGB32 media type candidate rejected; trying next candidate"
                );
                continue;
            }
            if let Ok(cur_mt) = unsafe { reader.GetCurrentMediaType(video_stream) }
                && let Some((w, h, stride)) = read_rgb32_geometry(&cur_mt)
            {
                let cur_fps = read_media_type_fps(&cur_mt);
                let actual_fps = if cur_fps > 0 { cur_fps } else { native_fps };
                negotiated = Some((w, h, stride, actual_fps));
                break;
            }
        }

        let (width, height, stride, actual_fps) = if let Some(ok) = negotiated {
            ok
        } else {
            let fallback_rgb = build_rgb32_media_type_from_native(None)?;
            unsafe {
                reader
                    .SetCurrentMediaType(video_stream, None, &fallback_rgb)
                    .map_err(|e| {
                        format_device_access_error("веб-камере", e.code().0, &e.to_string())
                    })?;
            }
            let cur_mt = unsafe { reader.GetCurrentMediaType(video_stream) }.map_err(|e| {
                format_device_access_error("веб-камере", e.code().0, &e.to_string())
            })?;
            let Some((width, height, stride)) = read_rgb32_geometry(&cur_mt) else {
                return Err("Не удалось прочитать видеоформат камеры".into());
            };
            let actual_fps = read_media_type_fps(&cur_mt);
            (width, height, stride, actual_fps)
        };
        Ok((reader, width, height, stride, actual_fps))
    })();

    match setup_res {
        Ok((reader, width, height, stride, actual_fps)) => Ok(OpenedMfCamera {
            source,
            reader,
            width,
            height,
            stride,
            actual_fps,
        }),
        Err(err) => {
            if let Ok(mut guard) = abort_slot.lock() {
                *guard = None;
            }
            unsafe {
                let _ = source.Shutdown();
            }
            Err(err)
        }
    }
}

fn run_camera_loop(
    config: VideoNoteCaptureConfig,
    shared: &SharedCaptureState,
    mux_tx: &mpsc::SyncSender<MuxPacket>,
    init_tx: &mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let _guard = MfScopeGuard::enter()?;
    let opened = open_mf_camera_reader(
        config.selected_camera_id.as_deref(),
        true,
        &shared.cam_abort,
        |mt| score_native_camera_format(mt, config.encode_dim, config.fps),
    )?;
    let source = opened.source;
    let reader = opened.reader;
    let mut src_w = opened.width;
    let mut src_h = opened.height;
    let mut stride = opened.stride;
    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    let _ = init_tx.send(Ok(()));

    let fps = config.fps.clamp(12, 30);
    let frame_step_hns = HNS_PER_SEC / i64::from(fps);
    let max_duration_ms = config.max_duration_secs.saturating_mul(1_000).max(1_000);
    let mut ts_gen = MonotonicStreamTimestamp::new(frame_step_hns / 4);
    let mut next_encode_hns: i64 = 0;

    while !shared.stop_flag.load(Ordering::Acquire) {
        let mut flags: u32 = 0;
        let mut _raw_ts: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;
        let read_res = unsafe {
            reader.ReadSample(
                video_stream,
                0,
                None,
                Some(&mut flags),
                Some(&mut _raw_ts),
                Some(&mut sample_opt),
            )
        };
        if read_res.is_err() || (flags & (MF_SOURCE_READERF_ERROR.0 as u32)) != 0 {
            break;
        }
        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
            && let Ok(new_mt) = unsafe { reader.GetCurrentMediaType(video_stream) }
            && let Ok(sz) = unsafe { new_mt.GetUINT64(&MF_MT_FRAME_SIZE) }
        {
            src_w = (sz >> 32) as u32;
            src_h = (sz & 0xFFFF_FFFF) as u32;
            stride = unsafe { new_mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|u| u as i32)
                .unwrap_or_else(|_| (src_w * 4) as i32);
            if stride == 0 {
                stride = (src_w * 4) as i32;
            }
        }
        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            if (flags & (MF_SOURCE_READERF_STREAMTICK.0 as u32)) == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            continue;
        };

        let Ok(buffer) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
            continue;
        };
        let Ok(lock) = BufferLock::lock(&buffer) else {
            continue;
        };

        if let Some(preview_bgra) = crop_resize_rgb32_square_bgra(
            lock.slice,
            src_w,
            src_h,
            stride,
            config.preview_dim,
            true,
        ) {
            if let Ok(mut prev_guard) = shared.latest_preview.lock() {
                *prev_guard = Some(CapturedVideoFrame {
                    width: config.preview_dim,
                    height: config.preview_dim,
                    bgra: preview_bgra,
                });
            }
            shared.preview_seq.fetch_add(1, Ordering::AcqRel);
        }

        // Wait in self-view preview until `begin_recording()` flips the gate; audio reader
        // also waits on `recording_epoch`, keeping A/V synchronized from t=0.
        if !shared.recording_active.load(Ordering::Acquire) {
            continue;
        }

        let epoch = *shared.recording_epoch.get_or_init(Instant::now);
        let elapsed = epoch.elapsed();
        let elapsed_ms = elapsed.as_millis().min(u128::from(u32::MAX)) as u32;
        shared.elapsed_ms.store(elapsed_ms, Ordering::Release);

        if elapsed_ms >= max_duration_ms {
            shared.limit_reached.store(true, Ordering::Release);
            shared.stop_flag.store(true, Ordering::Release);
            break;
        }

        let elapsed_hns = (elapsed.as_nanos() / 100).min(i64::MAX as u128) as i64;
        if elapsed_hns + frame_step_hns / 4 >= next_encode_hns
            && let Some(enc_bgra) = crop_resize_rgb32_square_bgra(
                lock.slice,
                src_w,
                src_h,
                stride,
                config.encode_dim,
                false,
            )
            && let Some(nv12) = bgra_to_nv12_bt601(&enc_bgra, config.encode_dim, config.encode_dim)
        {
            let ts_hns = ts_gen.next_hns(elapsed_hns);
            next_encode_hns = ts_hns + frame_step_hns;
            if let Err(mpsc::TrySendError::Disconnected(_)) = mux_tx.try_send(MuxPacket::Video {
                nv12,
                ts_hns,
                dur_hns: frame_step_hns,
            }) {
                break;
            }
        }
    }

    if let Ok(mut guard) = shared.cam_abort.lock() {
        *guard = None;
    }
    drop(reader);
    unsafe {
        let _ = source.Shutdown();
    }
    drop(source);
    Ok(())
}

fn spawn_mic_worker(
    config: VideoNoteCaptureConfig,
    shared: Arc<SharedCaptureState>,
    mux_tx: mpsc::SyncSender<MuxPacket>,
) -> Result<ReaderWorkerHandle, String> {
    let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let join = std::thread::Builder::new()
        .name("astra-mf-vn-mic".into())
        .spawn(move || {
            let outcome = run_mic_loop(config, &shared, &mux_tx, &init_tx);
            if let Err(err) = outcome {
                tracing::warn!(%err, "video note microphone worker exited with error");
                let _ = init_tx.send(Err(err));
            }
            let _ = done_tx.send(());
        })
        .map_err(|e| format!("Не удалось создать поток микрофона: {e}"))?;
    Ok(ReaderWorkerHandle {
        done_rx,
        join,
        init_rx,
    })
}

fn run_mic_loop(
    config: VideoNoteCaptureConfig,
    shared: &SharedCaptureState,
    mux_tx: &mpsc::SyncSender<MuxPacket>,
    init_tx: &mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let _guard = MfScopeGuard::enter()?;
    let activates = enum_mf_activates(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_AUDCAP_GUID)
        .map_err(|e| format_device_access_error("микрофону", e.code().0, &e.to_string()))?;
    let act = select_mic_activate(&activates, config.selected_input_id.as_deref())?;
    let source: IMFMediaSource = unsafe { act.ActivateObject() }
        .map_err(|e| format_device_access_error("микрофону", e.code().0, &e.to_string()))?;

    if let Ok(mut guard) = shared.mic_abort.lock() {
        *guard = Some(MtaSourceHandle(source.clone()));
    }

    let audio_stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
    let init_reader = (|| -> Result<(IMFSourceReader, bool, u32, u16), String> {
        let reader = unsafe { MFCreateSourceReaderFromMediaSource(&source, None) }
            .map_err(|e| format!("MFCreateSourceReaderFromMediaSource(mic) failed: {e}"))?;
        let all_streams = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
        unsafe {
            let _ = reader.SetStreamSelection(all_streams, false);
            reader
                .SetStreamSelection(audio_stream, true)
                .map_err(|e| format!("Не удалось выбрать аудиопоток микрофона: {e}"))?;
        }

        let req_float = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(mic float) failed: {e}"))?;
        let mut is_float = false;
        unsafe {
            let _ = req_float.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio);
            let _ = req_float.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float);
            if reader
                .SetCurrentMediaType(audio_stream, None, &req_float)
                .is_ok()
            {
                is_float = true;
            } else {
                let req_pcm = MFCreateMediaType()
                    .map_err(|e| format!("MFCreateMediaType(mic pcm) failed: {e}"))?;
                req_pcm
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| format!("SetGUID(mic major) failed: {e}"))?;
                req_pcm
                    .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                    .map_err(|e| format!("SetGUID(mic PCM) failed: {e}"))?;
                req_pcm
                    .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| format!("SetUINT32(mic bits) failed: {e}"))?;
                reader
                    .SetCurrentMediaType(audio_stream, None, &req_pcm)
                    .map_err(|e| format!("Не удалось настроить аудиоформат микрофона: {e}"))?;
            }
        }

        let cur_mt = unsafe { reader.GetCurrentMediaType(audio_stream) }
            .map_err(|e| format!("GetCurrentMediaType(mic) failed: {e}"))?;
        let rate = unsafe {
            cur_mt
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(48_000)
        }
        .max(8_000);
        let ch =
            unsafe { cur_mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(1) }.clamp(1, 8) as u16;
        Ok((reader, is_float, rate, ch))
    })();

    let (reader, is_float, mut src_rate, mut src_channels) = match init_reader {
        Ok(v) => v,
        Err(err) => {
            if let Ok(mut guard) = shared.mic_abort.lock() {
                *guard = None;
            }
            unsafe {
                let _ = source.Shutdown();
            }
            return Err(err);
        }
    };

    let _ = init_tx.send(Ok(()));

    let mut audio_ts = MonotonicStreamTimestamp::new(1);
    let mut pcm_f32_scratch: Vec<f32> = Vec::with_capacity(4096);

    while !shared.stop_flag.load(Ordering::Acquire) {
        let mut flags: u32 = 0;
        let mut _raw_ts: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;
        let read_res = unsafe {
            reader.ReadSample(
                audio_stream,
                0,
                None,
                Some(&mut flags),
                Some(&mut _raw_ts),
                Some(&mut sample_opt),
            )
        };
        if read_res.is_err() || (flags & (MF_SOURCE_READERF_ERROR.0 as u32)) != 0 {
            break;
        }
        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
            && let Ok(new_mt) = unsafe { reader.GetCurrentMediaType(audio_stream) }
        {
            src_rate = unsafe {
                new_mt
                    .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                    .unwrap_or(src_rate)
            }
            .max(8_000);
            src_channels = unsafe {
                new_mt
                    .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                    .unwrap_or(u32::from(src_channels))
            }
            .clamp(1, 8) as u16;
        }
        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            if (flags & (MF_SOURCE_READERF_STREAMTICK.0 as u32)) == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            continue;
        };

        // Hold audio packets until the first camera frame defines t=0 for clean lip-sync.
        let Some(epoch) = shared.recording_epoch.get() else {
            continue;
        };

        let Ok(buffer) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
            continue;
        };
        let Ok(lock) = BufferLock::lock(&buffer) else {
            continue;
        };

        pcm_f32_scratch.clear();
        if is_float {
            for &quad in lock.slice.as_chunks::<4>().0 {
                let v = f32::from_le_bytes(quad);
                pcm_f32_scratch.push(if v.is_finite() {
                    v.clamp(-1.0, 1.0)
                } else {
                    0.0
                });
            }
        } else {
            for &pair in lock.slice.as_chunks::<2>().0 {
                let s = i16::from_le_bytes(pair);
                pcm_f32_scratch.push(f32::from(s) / 32_768.0);
            }
        }

        let mono_48k = downmix_and_resample_to_mono_i16(
            &pcm_f32_scratch,
            src_channels,
            src_rate,
            VIDEO_NOTE_AUDIO_RATE,
        );
        if mono_48k.is_empty() {
            continue;
        }
        let dur_hns = audio_frames_duration_hns(mono_48k.len(), VIDEO_NOTE_AUDIO_RATE);
        let raw_elapsed_hns = (epoch.elapsed().as_nanos() / 100)
            .saturating_sub(dur_hns as u128)
            .min(i64::MAX as u128) as i64;
        let ts_hns = audio_ts.next_hns(raw_elapsed_hns);

        if let Err(mpsc::TrySendError::Disconnected(_)) = mux_tx.try_send(MuxPacket::Audio {
            pcm_i16: mono_48k,
            ts_hns,
            dur_hns,
        }) {
            break;
        }
    }

    if let Ok(mut guard) = shared.mic_abort.lock() {
        *guard = None;
    }
    drop(reader);
    unsafe {
        let _ = source.Shutdown();
    }
    drop(source);
    Ok(())
}

fn spawn_mux_worker(
    config: VideoNoteCaptureConfig,
    shared: Arc<SharedCaptureState>,
    mux_rx: mpsc::Receiver<MuxPacket>,
) -> Result<MuxWorkerHandle, String> {
    let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();
    let join = std::thread::Builder::new()
        .name("astra-mf-vn-mux".into())
        .spawn(move || -> Result<EncodedVideoNoteMp4, String> {
            let _guard = match MfScopeGuard::enter() {
                Ok(g) => g,
                Err(e) => {
                    let _ = init_tx.send(Err(e.clone()));
                    return Err(e);
                }
            };
            let sink = match MfMp4SinkSession::new(
                config.encode_dim,
                config.fps,
                config.video_bitrate_bps,
                VIDEO_NOTE_AUDIO_RATE,
            ) {
                Ok(s) => s,
                Err(e) => {
                    let _ = init_tx.send(Err(e.clone()));
                    return Err(e);
                }
            };
            let _ = init_tx.send(Ok(()));

            let mut frame_count: u32 = 0;
            while let Ok(pkt) = mux_rx.recv() {
                if shared.cancel_flag.load(Ordering::Acquire) {
                    return Err("Запись отменена".into());
                }
                match pkt {
                    MuxPacket::Video {
                        nv12,
                        ts_hns,
                        dur_hns,
                    } => {
                        sink.write_video_nv12(&nv12, ts_hns, dur_hns)?;
                        frame_count = frame_count.saturating_add(1);
                    }
                    MuxPacket::Audio {
                        pcm_i16,
                        ts_hns,
                        dur_hns,
                    } => {
                        sink.write_audio_pcm16(&pcm_i16, ts_hns, dur_hns)?;
                    }
                }
            }

            if shared.cancel_flag.load(Ordering::Acquire) {
                return Err("Запись отменена".into());
            }
            if frame_count == 0 {
                return Err(
                    "Не удалось записать кадры с веб-камеры (запись слишком короткая)".into(),
                );
            }
            let mp4_bytes = sink.finalize_into_vec()?;
            let elapsed_secs =
                ((shared.elapsed_ms.load(Ordering::Acquire) as f32) / 1000.0).round();
            let duration_secs = (elapsed_secs as u32).clamp(1, config.max_duration_secs.max(1));
            Ok(EncodedVideoNoteMp4 {
                mp4_bytes,
                duration_secs,
                frame_count,
            })
        })
        .map_err(|e| format!("Не удалось создать поток кодирования MP4: {e}"))?;
    Ok(MuxWorkerHandle { join, init_rx })
}

fn force_shutdown_slot(slot: &AbortSourceSlot) {
    if let Ok(mut guard) = slot.lock()
        && let Some(MtaSourceHandle(src)) = guard.take()
    {
        unsafe {
            let _ = src.Shutdown();
        }
    }
}

/// Continuous Windows MediaFoundation webcam streamer delivering landscape/native `BGRA`
/// frames without MP4 encoding or microphone capture (for LiveKit calls).
pub struct CameraStreamSession {
    stop_flag: Arc<AtomicBool>,
    tx_slot: FrameSenderSlot<CapturedVideoFrame>,
    abort_slot: AbortSourceSlot,
    negotiated_mode: CameraStreamNegotiatedMode,
    done_rx: Option<mpsc::Receiver<()>>,
    join: Option<JoinHandle<()>>,
}

impl CameraStreamSession {
    pub fn start(
        mut config: CameraStreamConfig,
    ) -> Result<(Self, mpsc::Receiver<CapturedVideoFrame>), String> {
        if config
            .selected_camera_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        {
            return Err("Видеокамера отключена в настройках".into());
        }
        config.max_width = if config.max_width == 0 {
            CAMERA_STREAM_MAX_WIDTH
        } else {
            config.max_width.clamp(160, 1920)
        };
        config.max_height = if config.max_height == 0 {
            CAMERA_STREAM_MAX_HEIGHT
        } else {
            config.max_height.clamp(120, 1080)
        };
        config.fps = if config.fps == 0 {
            CAMERA_STREAM_FPS
        } else {
            config
                .fps
                .clamp(CAMERA_STREAM_MIN_FPS, CAMERA_STREAM_MAX_FPS)
        };

        let (tx, rx) = mpsc::sync_channel::<CapturedVideoFrame>(2);
        let tx_slot = new_frame_tx_slot(tx);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let abort_slot: AbortSourceSlot = Arc::new(Mutex::new(None));
        let (init_tx, init_rx) = mpsc::channel::<Result<CameraStreamNegotiatedMode, String>>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let cfg_t = config.clone();
        let stop_t = stop_flag.clone();
        let tx_slot_t = tx_slot.clone();
        let abort_t = abort_slot.clone();
        let join = std::thread::Builder::new()
            .name("astra-mf-cam-stream".into())
            .spawn(move || {
                let outcome =
                    run_camera_stream_loop(cfg_t, &stop_t, &tx_slot_t, &abort_t, &init_tx);
                if let Err(err) = outcome {
                    tracing::warn!(%err, "camera stream worker exited with error");
                    let _ = init_tx.send(Err(err));
                }
                close_frame_tx_slot(&tx_slot_t);
                let _ = done_tx.send(());
            })
            .map_err(|e| format!("Не удалось создать поток веб-камеры: {e}"))?;

        let mut session = Self {
            stop_flag,
            tx_slot,
            abort_slot,
            negotiated_mode: CameraStreamNegotiatedMode {
                width: config.max_width,
                height: config.max_height,
                requested_fps: config.fps,
                actual_fps: config.fps,
            },
            done_rx: Some(done_rx),
            join: Some(join),
        };

        match init_rx.recv_timeout(Duration::from_secs(6)) {
            Ok(Ok(mode)) => {
                session.negotiated_mode = mode;
                Ok((session, rx))
            }
            Ok(Err(err)) => {
                session.stop();
                Err(err)
            }
            Err(_) => {
                session.stop();
                Err("Таймаут инициализации веб-камеры (6 с)".into())
            }
        }
    }

    pub fn negotiated_mode(&self) -> CameraStreamNegotiatedMode {
        self.negotiated_mode
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        close_frame_tx_slot(&self.tx_slot);
        let hung = self
            .done_rx
            .take()
            .is_some_and(|rx| rx.recv_timeout(Duration::from_millis(450)).is_err());
        if hung {
            let _guard = MfScopeGuard::enter().ok();
            force_shutdown_slot(&self.abort_slot);
        }
        if let Some(jh) = self.join.take()
            && jh.thread().id() != std::thread::current().id()
        {
            let _ = jh.join();
        }
    }
}

impl Drop for CameraStreamSession {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_camera_stream_loop(
    config: CameraStreamConfig,
    stop_flag: &AtomicBool,
    tx_slot: &FrameSenderSlot<CapturedVideoFrame>,
    abort_slot: &AbortSourceSlot,
    init_tx: &mpsc::Sender<Result<CameraStreamNegotiatedMode, String>>,
) -> Result<(), String> {
    let _guard = MfScopeGuard::enter()?;
    let opened = open_mf_camera_reader(
        config.selected_camera_id.as_deref(),
        !config.strict_device_match,
        abort_slot,
        |mt| score_landscape_camera_format(mt, config.max_width, config.max_height, config.fps),
    )?;
    let source = opened.source;
    let reader = opened.reader;
    let mut src_w = opened.width;
    let mut src_h = opened.height;
    let mut stride = opened.stride;
    let (dst_w, dst_h) =
        compute_camera_stream_dimensions(src_w, src_h, config.max_width, config.max_height)
            .unwrap_or((src_w, src_h));
    let raw_actual_fps = if opened.actual_fps > 0 {
        opened.actual_fps
    } else {
        config.fps
    };
    let actual_fps = raw_actual_fps.min(config.fps).max(1);
    let video_stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    let _ = init_tx.send(Ok(CameraStreamNegotiatedMode {
        width: dst_w,
        height: dst_h,
        requested_fps: config.fps,
        actual_fps,
    }));

    let min_interval = camera_capture_pacing_interval(config.fps);
    let mut last_emit = Instant::now() - min_interval;

    while !stop_flag.load(Ordering::Acquire) {
        let mut flags: u32 = 0;
        let mut _raw_ts: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;
        let read_res = unsafe {
            reader.ReadSample(
                video_stream,
                0,
                None,
                Some(&mut flags),
                Some(&mut _raw_ts),
                Some(&mut sample_opt),
            )
        };
        if read_res.is_err() || (flags & (MF_SOURCE_READERF_ERROR.0 as u32)) != 0 {
            break;
        }
        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
            && let Ok(new_mt) = unsafe { reader.GetCurrentMediaType(video_stream) }
            && let Some((nw, nh, nstride)) = read_rgb32_geometry(&new_mt)
        {
            src_w = nw;
            src_h = nh;
            stride = nstride;
        }
        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            if (flags & (MF_SOURCE_READERF_STREAMTICK.0 as u32)) == 0 {
                std::thread::sleep(Duration::from_millis(2));
            }
            continue;
        };

        if last_emit.elapsed() < min_interval {
            continue;
        }
        let Ok(buffer) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
            continue;
        };
        let Ok(lock) = BufferLock::lock(&buffer) else {
            continue;
        };
        let Some((dst_w, dst_h)) =
            compute_camera_stream_dimensions(src_w, src_h, config.max_width, config.max_height)
        else {
            continue;
        };
        if let Some(bgra) =
            normalize_rgb32_to_bgra(lock.slice, src_w, src_h, stride, dst_w, dst_h, false)
        {
            last_emit = Instant::now();
            if !try_send_frame_on_slot(
                tx_slot,
                CapturedVideoFrame {
                    width: dst_w,
                    height: dst_h,
                    bgra,
                },
            ) {
                break;
            }
        }
    }

    if let Ok(mut guard) = abort_slot.lock() {
        *guard = None;
    }
    drop(reader);
    unsafe {
        let _ = source.Shutdown();
    }
    drop(source);
    Ok(())
}

impl VideoNoteCaptureSession {
    /// Starts native Windows webcam + microphone capture immediately into an in-memory
    /// `H.264 + AAC` `.mp4` pipeline with live mirrored `BGRA` preview frames.
    pub fn start(config: VideoNoteCaptureConfig) -> Result<Self, String> {
        Self::start_with_mode(config, true)
    }

    /// Starts native Windows webcam + microphone capture in self-view preview mode.
    /// Preview frames stream right away while MP4 encoding waits until `begin_recording()`.
    pub fn start_preview(config: VideoNoteCaptureConfig) -> Result<Self, String> {
        Self::start_with_mode(config, false)
    }

    fn start_with_mode(
        mut config: VideoNoteCaptureConfig,
        start_recording_immediately: bool,
    ) -> Result<Self, String> {
        if config.encode_dim < 16 || (config.encode_dim & 1) != 0 {
            config.encode_dim = crate::VIDEO_NOTE_ENCODE_DIM;
        }
        if config.preview_dim < 16 {
            config.preview_dim = crate::VIDEO_NOTE_PREVIEW_DIM;
        }
        config.fps = config.fps.clamp(12, 30);
        config.max_duration_secs = config
            .max_duration_secs
            .clamp(1, crate::VIDEO_NOTE_MAX_DURATION_SECS);

        if config
            .selected_camera_id
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| s.eq_ignore_ascii_case("none"))
        {
            return Err("Видеокамера отключена в настройках".into());
        }

        let shared = Arc::new(SharedCaptureState {
            stop_flag: AtomicBool::new(false),
            cancel_flag: AtomicBool::new(false),
            recording_active: AtomicBool::new(start_recording_immediately),
            limit_reached: AtomicBool::new(false),
            elapsed_ms: AtomicU32::new(0),
            preview_seq: AtomicU64::new(0),
            latest_preview: Mutex::new(None),
            recording_epoch: OnceLock::new(),
            cam_abort: Arc::new(Mutex::new(None)),
            mic_abort: Arc::new(Mutex::new(None)),
        });

        let (mux_tx, mux_rx) = mpsc::sync_channel::<MuxPacket>(64);
        let mux = spawn_mux_worker(config.clone(), shared.clone(), mux_rx)?;

        let cam = spawn_camera_worker(config.clone(), shared.clone(), mux_tx.clone())?;
        let mic = spawn_mic_worker(config, shared.clone(), mux_tx)?;

        let mut session = Self {
            shared,
            cam_done_rx: Some(cam.done_rx),
            mic_done_rx: Some(mic.done_rx),
            cam_join: Some(cam.join),
            mic_join: Some(mic.join),
            mux_join: Some(mux.join),
            finished: false,
        };

        let wait_init =
            |rx: mpsc::Receiver<Result<(), String>>, label: &str| -> Result<(), String> {
                match rx.recv_timeout(Duration::from_secs(6)) {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(format!("Таймаут инициализации {label}")),
                }
            };

        if let Err(err) = wait_init(mux.init_rx, "MP4-кодера")
            .and_then(|()| wait_init(cam.init_rx, "веб-камеры"))
            .and_then(|()| wait_init(mic.init_rx, "микрофона"))
        {
            session.shutdown_internal(true);
            return Err(err);
        }

        Ok(session)
    }

    pub fn begin_recording(&self) {
        self.shared.recording_active.store(true, Ordering::Release);
    }

    pub fn is_recording(&self) -> bool {
        self.shared.recording_active.load(Ordering::Acquire)
    }

    pub fn take_latest_preview_frame(&self) -> Option<CapturedVideoFrame> {
        self.shared.latest_preview.lock().ok()?.take()
    }

    pub fn preview_sequence(&self) -> u64 {
        self.shared.preview_seq.load(Ordering::Acquire)
    }

    pub fn elapsed_secs(&self) -> f32 {
        (self.shared.elapsed_ms.load(Ordering::Acquire) as f32) / 1000.0
    }

    pub fn reached_limit(&self) -> bool {
        self.shared.limit_reached.load(Ordering::Acquire)
    }

    fn stop_readers_and_join(&mut self) {
        self.shared.stop_flag.store(true, Ordering::Release);

        let wait_reader = |done_rx_opt: &mut Option<mpsc::Receiver<()>>, slot: &AbortSourceSlot| {
            let hung = done_rx_opt
                .take()
                .is_some_and(|rx| rx.recv_timeout(Duration::from_millis(450)).is_err());
            if hung {
                if let Ok(_guard) = MfScopeGuard::enter() {
                    force_shutdown_slot(slot);
                } else {
                    force_shutdown_slot(slot);
                }
            }
        };

        wait_reader(&mut self.cam_done_rx, &self.shared.cam_abort);
        wait_reader(&mut self.mic_done_rx, &self.shared.mic_abort);

        if let Some(jh) = self.cam_join.take() {
            let _ = jh.join();
        }
        if let Some(jh) = self.mic_join.take() {
            let _ = jh.join();
        }
    }

    fn shutdown_internal(&mut self, cancel: bool) -> Option<Result<EncodedVideoNoteMp4, String>> {
        if self.finished {
            return None;
        }
        self.finished = true;
        if cancel {
            self.shared.cancel_flag.store(true, Ordering::Release);
        }
        self.stop_readers_and_join();
        self.mux_join.take().map(|jh| match jh.join() {
            Ok(res) => res,
            Err(_) => Err("Поток кодирования MP4 завершился аварийно".into()),
        })
    }

    pub fn stop_and_encode_detailed(mut self) -> Result<EncodedVideoNoteMp4, String> {
        self.shutdown_internal(false)
            .unwrap_or_else(|| Err("Сессия записи уже завершена".into()))
    }

    pub fn stop_and_encode(self) -> Result<Vec<u8>, String> {
        self.stop_and_encode_detailed().map(|r| r.mp4_bytes)
    }

    pub fn cancel(mut self) {
        let _ = self.shutdown_internal(true);
    }
}

impl Drop for VideoNoteCaptureSession {
    fn drop(&mut self) {
        let _ = self.shutdown_internal(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_decode::decode_video_note_bytes_mf;

    #[test]
    fn camera_none_and_access_denied_messages_are_clear() {
        let err = VideoNoteCaptureSession::start(VideoNoteCaptureConfig {
            selected_camera_id: Some("none".into()),
            ..Default::default()
        })
        .err()
        .expect("camera 'none' must fail cleanly");
        assert!(err.contains("отключена"), "unexpected msg={err}");

        let denied = format_device_access_error("веб-камере", E_ACCESSDENIED.0, "Access Denied");
        assert!(denied.contains("конфиденциальности"));
        let locked = format_device_access_error(
            "веб-камере",
            MF_E_VIDEO_DEVICE_LOCKED_HR,
            "MF_E_VIDEO_DEVICE_LOCKED",
        );
        assert!(locked.contains("занято"), "unexpected locked msg={locked}");
        let sharing = format_device_access_error(
            "веб-камере",
            ERROR_SHARING_VIOLATION_HR,
            "sharing violation",
        );
        assert!(
            sharing.contains("занято"),
            "unexpected sharing msg={sharing}"
        );
        let inv = format_device_access_error(
            "веб-камере",
            MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED_HR,
            "invalidated",
        );
        assert!(inv.contains("отключено"), "unexpected inv msg={inv}");

        let empty = select_camera_activate(&[], None).unwrap_err();
        assert!(empty.contains("не найдена"));

        let stream_none = CameraStreamSession::start(CameraStreamConfig {
            selected_camera_id: Some("none".into()),
            ..Default::default()
        })
        .err()
        .expect("CameraStreamSession 'none' must fail cleanly");
        assert!(stream_none.contains("отключена"));

        let strict_missing = CameraStreamSession::start(CameraStreamConfig {
            selected_camera_id: Some("__definitely_missing_camera_id__".into()),
            strict_device_match: true,
            ..Default::default()
        })
        .err()
        .expect("strict_device_match missing id must fail cleanly");
        assert!(
            strict_missing.contains("не найдена") || strict_missing.contains("отключена"),
            "unexpected strict_missing msg={strict_missing}"
        );
    }

    fn is_missing_codec_mft_error(err: &str) -> bool {
        let lower = err.to_ascii_lowercase();
        lower.contains("0xc00d5212") || lower.contains("0x80040154") || lower.contains("0xc00d36d5")
    }

    #[test]
    fn in_memory_mf_byte_stream_supports_sync_and_async_rw_and_seek() {
        let (bs, ram) = InMemoryMfByteStream::new_pair();
        unsafe {
            let caps = bs.GetCapabilities().expect("GetCapabilities");
            assert_eq!(
                caps,
                MFBYTESTREAM_IS_READABLE | MFBYTESTREAM_IS_WRITABLE | MFBYTESTREAM_IS_SEEKABLE
            );

            let written = bs.Write(b"ftypmp42_payload").expect("Write");
            assert_eq!(written, 16);
            assert_eq!(bs.GetLength().expect("GetLength"), 16);
            assert_eq!(bs.GetCurrentPosition().expect("GetCurrentPosition"), 16);

            let pos = bs.Seek(msoBegin, 4, 0).expect("Seek begin");
            assert_eq!(pos, 4);
            assert_eq!(bs.Write(b"isom").expect("Patch bytes 4..8"), 4);

            let pos = bs.Seek(msoCurrent, -8, 0).expect("Seek current");
            assert_eq!(pos, 0);
            assert!(!bs.IsEndOfStream().expect("IsEndOfStream").as_bool());

            let mut read_buf = [0u8; 16];
            let mut read_n = 0u32;
            bs.Read(&mut read_buf, &mut read_n).expect("Read");
            assert_eq!(read_n, 16);
            assert_eq!(&read_buf, b"ftypisom_payload");
            assert!(bs.IsEndOfStream().expect("IsEndOfStream at EOF").as_bool());

            bs.Flush().expect("Flush");
            bs.Close().expect("Close");
        }
        let guard = ram.lock().expect("ram lock");
        assert!(guard.closed);
        assert_eq!(&guard.data, b"ftypisom_payload");
    }

    #[test]
    fn mf_sink_writer_encodes_synthetic_nv12_and_pcm_and_roundtrips_decode() {
        let _guard = MfScopeGuard::enter().expect("MfScopeGuard::enter");
        let sink = match MfMp4SinkSession::new(
            crate::VIDEO_NOTE_ENCODE_DIM,
            crate::VIDEO_NOTE_FPS,
            crate::VIDEO_NOTE_BITRATE_BPS,
            VIDEO_NOTE_AUDIO_RATE,
        ) {
            Ok(s) => s,
            Err(err) if is_missing_codec_mft_error(&err) => {
                // In stripped Windows Server / Wine / N-edition CI environments without
                // inbox H.264/AAC MFTs, skip cleanly instead of flaking.
                eprintln!(
                    "SKIPPING synthetic MF SinkWriter roundtrip (no inbox H.264/AAC MFT): {err}"
                );
                return;
            }
            Err(err) => panic!("MfMp4SinkSession::new failed unexpectedly: {err}"),
        };

        let dim = crate::VIDEO_NOTE_ENCODE_DIM;
        let fps = crate::VIDEO_NOTE_FPS;
        let frame_dur_hns = HNS_PER_SEC / i64::from(fps);
        let frame_count = 14u32; // ~0.58s video

        for idx in 0..frame_count {
            let mut bgra = vec![0u8; (dim * dim * 4) as usize];
            for y in 0..dim {
                for x in 0..dim {
                    let off = ((y * dim + x) * 4) as usize;
                    bgra[off] = ((x + idx * 14) % 255) as u8;
                    bgra[off + 1] = ((y + idx * 9) % 255) as u8;
                    bgra[off + 2] = ((idx * 18) % 255) as u8;
                    bgra[off + 3] = 0xFF;
                }
            }
            let nv12 = bgra_to_nv12_bt601(&bgra, dim, dim).expect("synthetic NV12");
            sink.write_video_nv12(&nv12, i64::from(idx) * frame_dur_hns, frame_dur_hns)
                .expect("write synthetic video frame");
        }

        let audio_chunk_samples = 960usize; // 20 ms at 48 kHz
        let total_audio_chunks = 28usize; // 560 ms audio
        let audio_dur_hns = audio_frames_duration_hns(audio_chunk_samples, VIDEO_NOTE_AUDIO_RATE);
        for chunk_idx in 0..total_audio_chunks {
            let mut pcm = Vec::with_capacity(audio_chunk_samples);
            for s in 0..audio_chunk_samples {
                let n = chunk_idx * audio_chunk_samples + s;
                let phase =
                    (n as f32) * 440.0 * std::f32::consts::TAU / (VIDEO_NOTE_AUDIO_RATE as f32);
                pcm.push((phase.sin() * 0.4 * 32_767.0) as i16);
            }
            sink.write_audio_pcm16(&pcm, (chunk_idx as i64) * audio_dur_hns, audio_dur_hns)
                .expect("write synthetic audio chunk");
        }

        let mp4_bytes = sink
            .finalize_into_vec()
            .expect("finalize synthetic MP4 into RAM");
        assert_eq!(&mp4_bytes[4..8], b"ftyp");
        assert!(mp4_bytes.len() > 1024, "tiny mp4: {}", mp4_bytes.len());

        let decoded = decode_video_note_bytes_mf(
            &mp4_bytes,
            "videonote_1s_test.mp4",
            Some("video/mp4"),
            176,
            12,
        )
        .expect("decode_video_note_bytes_mf must decode synthetic SinkWriter MP4");

        assert_eq!((decoded.width, decoded.height), (176, 176));
        assert!(
            !decoded.frames.is_empty(),
            "roundtrip produced 0 decoded video frames"
        );
        let audio = decoded
            .audio
            .expect("roundtrip MP4 must contain decoded AAC audio track");
        let peak = audio
            .samples_f32
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            peak > 0.1,
            "decoded AAC audio track appears silent: peak={peak}"
        );
        eprintln!(
            "Synthetic MF SinkWriter roundtrip OK: mp4={} bytes, decoded_frames={}, audio_samples={}, peak={:.3}",
            mp4_bytes.len(),
            decoded.frames.len(),
            audio.samples_f32.len(),
            peak
        );
    }
}
