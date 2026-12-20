use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{IUnknown, Interface, implement};

use crate::CapturedAudioFrame;

const WAVE_FORMAT_PCM: u16 = 1;
const TARGET_SAMPLE_RATE: u32 = 48_000;
const TARGET_CHANNELS: u16 = 2;

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    tx: std::sync::Mutex<Option<mpsc::Sender<Result<IAudioClient, String>>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        operation: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let res = (|| -> Result<IAudioClient, String> {
            let op = operation
                .as_ref()
                .ok_or_else(|| "null ActivateAudioInterfaceAsyncOperation".to_string())?;
            let mut hr = windows::core::HRESULT(0);
            let mut iface: Option<IUnknown> = None;
            unsafe {
                op.GetActivateResult(&mut hr, &mut iface)
                    .map_err(|e| format!("GetActivateResult failed: {e}"))?;
            }
            if hr.is_err() {
                return Err(format!("WASAPI Process Loopback activation HR: {hr:?}"));
            }
            let unk = iface.ok_or_else(|| "null activated IUnknown".to_string())?;
            unk.cast::<IAudioClient>()
                .map_err(|e| format!("cast to IAudioClient failed: {e}"))
        })();
        if let Ok(mut guard) = self.tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(res);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLoopbackMode {
    IncludeProcessTree,
    ExcludeProcessTree,
}

/// Captures 48 kHz stereo PCM audio via Windows 10 20348+ / Windows 11 WASAPI Process Loopback
/// (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`), either isolating a target app/game process tree
/// (`IncludeProcessTree`) or capturing all system audio while excluding Astra Nexus itself
/// (`ExcludeProcessTree`), ensuring friends never hear their own voices!
pub struct WasapiProcessLoopbackCapture {
    running: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
}

impl WasapiProcessLoopbackCapture {
    pub fn start(target_process_id: u32) -> Result<(Self, Receiver<CapturedAudioFrame>), String> {
        Self::start_with_mode(target_process_id, ProcessLoopbackMode::IncludeProcessTree)
    }

    pub fn start_system_excluding_pid(
        exclude_process_id: u32,
    ) -> Result<(Self, Receiver<CapturedAudioFrame>), String> {
        Self::start_with_mode(exclude_process_id, ProcessLoopbackMode::ExcludeProcessTree)
    }

    pub fn start_with_mode(
        target_process_id: u32,
        mode: ProcessLoopbackMode,
    ) -> Result<(Self, Receiver<CapturedAudioFrame>), String> {
        if target_process_id == 0 {
            return Err("target_process_id must be non-zero".into());
        }
        let running = Arc::new(AtomicBool::new(true));
        let run_flag = running.clone();
        let (frame_tx, frame_rx) = mpsc::sync_channel(32);
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();

        let join_handle = std::thread::Builder::new()
            .name(format!("astra-wasapi-loopback-{target_process_id}"))
            .spawn(move || {
                let hr_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                if hr_com.is_err() {
                    let _ = init_tx.send(Err(format!("CoInitializeEx failed: {hr_com:?}")));
                    return;
                }

                let run_res = run_process_loopback_thread(
                    target_process_id,
                    mode,
                    run_flag,
                    frame_tx,
                    init_tx,
                );
                if let Err(err) = run_res {
                    tracing::warn!(target_process_id, ?mode, %err, "WASAPI Process Loopback stopped");
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .map_err(|e| format!("failed to spawn WASAPI loopback thread: {e}"))?;

        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                running.store(false, Ordering::SeqCst);
                let _ = join_handle.join();
                return Err(err);
            }
            Err(_) => {
                running.store(false, Ordering::SeqCst);
                return Err("WASAPI Process Loopback init timed out".to_string());
            }
        }

        Ok((
            Self {
                running,
                join_handle: Some(join_handle),
            },
            frame_rx,
        ))
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiProcessLoopbackCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_process_loopback_thread(
    target_process_id: u32,
    mode: ProcessLoopbackMode,
    running: Arc<AtomicBool>,
    frame_tx: SyncSender<CapturedAudioFrame>,
    init_tx: mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let loopback_mode = match mode {
        ProcessLoopbackMode::IncludeProcessTree => {
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
        }
        ProcessLoopbackMode::ExcludeProcessTree => {
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        }
    };
    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_process_id,
                ProcessLoopbackMode: loopback_mode,
            },
        },
    };

    // Pack AUDIOCLIENT_ACTIVATION_PARAMS into a VT_BLOB PROPVARIANT per Microsoft WASAPI docs.
    // Wrapped in `ManuallyDrop` BEFORE writing `pBlobData` so an early `?` error from
    // `ActivateAudioInterfaceAsync` NEVER runs `PropVariantClear` -> `CoTaskMemFree` on stack memory!
    let mut prop = ManuallyDrop::new(PROPVARIANT::default());
    unsafe {
        let inner = &mut prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob.cbSize = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        inner.Anonymous.blob.pBlobData = (&mut activation_params as *mut _) as *mut u8;
    }

    let (act_tx, act_rx) = mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
        tx: std::sync::Mutex::new(Some(act_tx)),
    }
    .into();

    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &handler,
        )
        .map_err(|e| {
            let msg = format!("ActivateAudioInterfaceAsync failed: {e}");
            let _ = init_tx.send(Err(msg.clone()));
            msg
        })?
    };

    let audio_client = match act_rx.recv_timeout(Duration::from_secs(4)) {
        Ok(Ok(cli)) => cli,
        Ok(Err(e)) => {
            let _ = init_tx.send(Err(e.clone()));
            return Err(e);
        }
        Err(_) => {
            let msg = "WASAPI activation callback timed out".to_string();
            let _ = init_tx.send(Err(msg.clone()));
            return Err(msg);
        }
    };

    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM,
        nChannels: TARGET_CHANNELS,
        nSamplesPerSec: TARGET_SAMPLE_RATE,
        nAvgBytesPerSec: TARGET_SAMPLE_RATE * u32::from(TARGET_CHANNELS) * 2,
        nBlockAlign: TARGET_CHANNELS * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };

    unsafe {
        audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                200_000, // 20 ms buffer in 100-ns units
                0,
                &fmt,
                None,
            )
            .map_err(|e| {
                let msg = format!("IAudioClient::Initialize loopback failed: {e}");
                let _ = init_tx.send(Err(msg.clone()));
                msg
            })?;
    }

    let capture_client: IAudioCaptureClient = unsafe {
        audio_client.GetService().map_err(|e| {
            let msg = format!("IAudioClient::GetService(IAudioCaptureClient) failed: {e}");
            let _ = init_tx.send(Err(msg.clone()));
            msg
        })?
    };

    unsafe {
        audio_client.Start().map_err(|e| {
            let msg = format!("IAudioClient::Start failed: {e}");
            let _ = init_tx.send(Err(msg.clone()));
            msg
        })?;
    }

    let _ = init_tx.send(Ok(()));

    while running.load(Ordering::Relaxed) {
        let mut packet_len = match unsafe { capture_client.GetNextPacketSize() } {
            Ok(n) => n,
            Err(_) => {
                // Endpoint invalidated / target process terminated — exit loop cleanly so COM uninitializes.
                break;
            }
        };
        if packet_len == 0 {
            std::thread::sleep(Duration::from_millis(5));
            continue;
        }
        while packet_len > 0 && running.load(Ordering::Relaxed) {
            let mut data_ptr = std::ptr::null_mut();
            let mut num_frames = 0u32;
            let mut flags = 0u32;
            let got = unsafe {
                capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
            };
            if got.is_err() {
                break;
            }
            let sample_count = (num_frames as usize).saturating_mul(usize::from(TARGET_CHANNELS));
            let silent_flag = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
            let pcm_opt = if sample_count == 0 {
                None
            } else if (flags & silent_flag) != 0 {
                crate::decode_wasapi_pcm_packet(None, crate::WASAPI_BUFFERFLAG_SILENT, sample_count)
            } else if !data_ptr.is_null() {
                let byte_len = sample_count.saturating_mul(2);
                let raw = unsafe { std::slice::from_raw_parts(data_ptr.cast_const(), byte_len) };
                crate::decode_wasapi_pcm_packet(Some(raw), flags, sample_count)
            } else {
                None
            };
            if let Some(pcm_i16) = pcm_opt {
                match frame_tx.try_send(CapturedAudioFrame {
                    sample_rate: TARGET_SAMPLE_RATE,
                    channels: TARGET_CHANNELS,
                    pcm_i16,
                }) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => {
                        unsafe {
                            let _ = capture_client.ReleaseBuffer(num_frames);
                        }
                        running.store(false, Ordering::SeqCst);
                        break;
                    }
                }
            }
            unsafe {
                let _ = capture_client.ReleaseBuffer(num_frames);
            }
            packet_len = match unsafe { capture_client.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => {
                    running.store(false, Ordering::SeqCst);
                    break;
                }
            };
        }
    }

    unsafe {
        let _ = audio_client.Stop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_system_excluding_pid_rejects_zero_pid() {
        assert!(WasapiProcessLoopbackCapture::start_system_excluding_pid(0).is_err());
        assert!(WasapiProcessLoopbackCapture::start(0).is_err());
    }
}
