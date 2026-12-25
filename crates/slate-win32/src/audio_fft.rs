//! Zero-idle native WASAPI loopback capture feeding `slate_core::visualizer`.
//!
//! Strict zero-idle guarantees:
//! - In `Suspended` (fullscreen-hidden): `IAudioClient` and `IAudioCaptureClient` are stopped
//!   and dropped immediately; no peak polling occurs (0% CPU).
//! - In `Idle` (silence >= 2.0 s, `peak < 0.002`): `IAudioClient` and `IAudioCaptureClient`
//!   are stopped and dropped immediately; wakes via lightweight `IAudioMeterInformation::GetPeakValue`
//!   every `250 ms` and cleanly recreates loopback capture on `peak >= 0.002`.
//! - Rebinds automatically when the default audio render endpoint changes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use crossbeam_channel::{Receiver, Sender, bounded};
use slate_core::{
    SpectrumAnalyzer, VIS_BAND_COUNT, VIS_PEAK_THRESHOLD, VisualizerDecay, VisualizerMode,
    VisualizerStateMachine,
};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    IMMNotificationClient, MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    WAVE_FORMAT_PCM, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::GUID;

use crate::audio::{EnumeratorNotifyGuard, RenderDeviceNotify, read_device_friendly_name};
use crate::{ComInitGuard, OwnedCoTaskMem};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const IDLE_METER_POLL_INTERVAL: Duration = Duration::from_millis(250);
const REFTIMES_PER_100MS: i64 = 1_000_000;

/// Live snapshot emitted by `VisualizerEngine`.
#[derive(Debug, Clone, PartialEq)]
pub struct VisualizerSnapshot {
    pub mode: VisualizerMode,
    pub bands: [f32; VIS_BAND_COUNT],
    pub peak: f32,
    /// Explicitly reports whether `IAudioClient` / `IAudioCaptureClient` are currently active.
    pub loopback_active: bool,
    pub device_name: String,
    pub sample_rate: u32,
    pub target_fps: Option<u32>,
}

impl Default for VisualizerSnapshot {
    fn default() -> Self {
        Self {
            mode: VisualizerMode::Idle,
            bands: [0.0; VIS_BAND_COUNT],
            peak: 0.0,
            loopback_active: false,
            device_name: "Unknown Device".to_string(),
            sample_rate: 48_000,
            target_fps: None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SampleEncoding {
    Float32,
    Pcm16,
    Pcm24Packed,
    Pcm32,
}

#[derive(Debug, Clone, Copy)]
struct MixFormat {
    sample_rate: u32,
    channels: usize,
    block_align: usize,
    encoding: SampleEncoding,
}

fn parse_mix_format(raw: *const WAVEFORMATEX) -> Option<MixFormat> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: pointer returned by `IAudioClient::GetMixFormat`.
    let wfx = unsafe { &*raw };
    let channels = wfx.nChannels as usize;
    let block_align = wfx.nBlockAlign as usize;
    let sample_rate = wfx.nSamplesPerSec;
    if channels == 0 || block_align == 0 || sample_rate == 0 {
        return None;
    }

    let encoding = if wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT && wfx.wBitsPerSample == 32 {
        SampleEncoding::Float32
    } else if wfx.wFormatTag == WAVE_FORMAT_PCM as u16 {
        match wfx.wBitsPerSample {
            16 => SampleEncoding::Pcm16,
            24 => SampleEncoding::Pcm24Packed,
            32 => SampleEncoding::Pcm32,
            _ => return None,
        }
    } else if wfx.wFormatTag == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
        // SAFETY: `cbSize >= 22` guarantees a full `WAVEFORMATEXTENSIBLE` struct.
        let ext = unsafe { &*raw.cast::<WAVEFORMATEXTENSIBLE>() };
        // Read packed unaligned field safely via copy.
        let sub_format = unsafe { std::ptr::addr_of!(ext.SubFormat).read_unaligned() };
        if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && wfx.wBitsPerSample == 32 {
            SampleEncoding::Float32
        } else if sub_format == KSDATAFORMAT_SUBTYPE_PCM {
            match wfx.wBitsPerSample {
                16 => SampleEncoding::Pcm16,
                24 => SampleEncoding::Pcm24Packed,
                32 => SampleEncoding::Pcm32,
                _ => return None,
            }
        } else {
            return None;
        }
    } else {
        return None;
    };

    Some(MixFormat {
        sample_rate,
        channels,
        block_align,
        encoding,
    })
}

/// RAII wrapper for an active WASAPI loopback stream. Stops & releases both COM objects on `Drop`.
struct ActiveLoopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: MixFormat,
}

impl ActiveLoopback {
    fn open(enumerator: &IMMDeviceEnumerator) -> Result<Self> {
        // SAFETY: called on our MTA worker thread with valid `enumerator`.
        let device = unsafe {
            enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("GetDefaultAudioEndpoint")?
        };
        let client: IAudioClient = unsafe {
            device
                .Activate(CLSCTX_ALL, None)
                .context("Activate(IAudioClient)")?
        };
        let raw_fmt = unsafe { client.GetMixFormat().context("GetMixFormat")? };
        let _fmt_guard = OwnedCoTaskMem(raw_fmt.cast());
        let format = parse_mix_format(raw_fmt)
            .context("unsupported WASAPI mix format for loopback capture")?;

        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    REFTIMES_PER_100MS,
                    0,
                    raw_fmt,
                    None,
                )
                .context("IAudioClient::Initialize(LOOPBACK)")?;
        }
        let capture: IAudioCaptureClient = unsafe {
            client
                .GetService()
                .context("IAudioClient::GetService(IAudioCaptureClient)")?
        };
        unsafe {
            client.Start().context("IAudioClient::Start")?;
        }
        Ok(Self {
            client,
            capture,
            format,
        })
    }

    /// Drains all currently queued loopback packets into `mono_out` and returns the max peak.
    /// Returns `Err(true)` if the device was invalidated and must be rebound.
    fn drain_mono(&self, mono_out: &mut Vec<f32>) -> std::result::Result<f32, bool> {
        mono_out.clear();
        let mut max_peak = 0.0f32;
        let fmt = self.format;

        loop {
            let packet_frames = match unsafe { self.capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(err) if err.code() == AUDCLNT_E_DEVICE_INVALIDATED => return Err(true),
                Err(_) => return Err(false),
            };
            if packet_frames == 0 {
                break;
            }

            let mut data_ptr = std::ptr::null_mut::<u8>();
            let mut frames_read = 0u32;
            let mut flags = 0u32;
            match unsafe {
                self.capture
                    .GetBuffer(&mut data_ptr, &mut frames_read, &mut flags, None, None)
            } {
                Ok(()) => {}
                Err(err) if err.code() == AUDCLNT_E_DEVICE_INVALIDATED => return Err(true),
                Err(_) => return Err(false),
            }

            let silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null();
            if silent {
                mono_out.resize(mono_out.len() + frames_read as usize, 0.0);
            } else {
                let total_bytes = frames_read as usize * fmt.block_align;
                // SAFETY: WASAPI guarantees `frames_read * block_align` readable bytes until `ReleaseBuffer`.
                let bytes = unsafe { std::slice::from_raw_parts(data_ptr, total_bytes) };
                let inv_ch = 1.0 / fmt.channels as f32;
                mono_out.reserve(frames_read as usize);

                for frame in bytes.chunks_exact(fmt.block_align) {
                    let mut sum = 0.0f32;
                    for ch in 0..fmt.channels {
                        let sample = match fmt.encoding {
                            SampleEncoding::Float32 => {
                                let off = ch * 4;
                                if off + 4 <= frame.len() {
                                    f32::from_le_bytes([
                                        frame[off],
                                        frame[off + 1],
                                        frame[off + 2],
                                        frame[off + 3],
                                    ])
                                } else {
                                    0.0
                                }
                            }
                            SampleEncoding::Pcm16 => {
                                let off = ch * 2;
                                if off + 2 <= frame.len() {
                                    f32::from(i16::from_le_bytes([frame[off], frame[off + 1]]))
                                        / 32_768.0
                                } else {
                                    0.0
                                }
                            }
                            SampleEncoding::Pcm24Packed => {
                                let off = ch * 3;
                                if off + 3 <= frame.len() {
                                    let raw = i32::from_le_bytes([
                                        frame[off],
                                        frame[off + 1],
                                        frame[off + 2],
                                        if frame[off + 2] & 0x80 != 0 {
                                            0xFF
                                        } else {
                                            0x00
                                        },
                                    ]);
                                    raw as f32 / 8_388_608.0
                                } else {
                                    0.0
                                }
                            }
                            SampleEncoding::Pcm32 => {
                                let off = ch * 4;
                                if off + 4 <= frame.len() {
                                    let raw = i32::from_le_bytes([
                                        frame[off],
                                        frame[off + 1],
                                        frame[off + 2],
                                        frame[off + 3],
                                    ]);
                                    raw as f32 / 2_147_483_648.0
                                } else {
                                    0.0
                                }
                            }
                        };
                        if sample.is_finite() {
                            sum += sample;
                        }
                    }
                    let mono = (sum * inv_ch).clamp(-1.0, 1.0);
                    let abs_m = mono.abs();
                    if abs_m > max_peak {
                        max_peak = abs_m;
                    }
                    mono_out.push(mono);
                }
            }

            let _ = unsafe { self.capture.ReleaseBuffer(frames_read) };
        }

        Ok(max_peak)
    }
}

impl Drop for ActiveLoopback {
    fn drop(&mut self) {
        // SAFETY: stops the WASAPI stream before `capture` and `client` release COM refs.
        let _ = unsafe { self.client.Stop() };
    }
}

enum VisCmd {
    Power {
        on_battery: bool,
        battery_saver: bool,
    },
    FullscreenHidden(bool),
    Decay(VisualizerDecay),
    Shutdown,
}

/// Safe handle to the zero-idle WASAPI FFT Visualizer worker thread.
pub struct VisualizerEngine {
    cmd_tx: Sender<VisCmd>,
    events_rx: Receiver<VisualizerSnapshot>,
    snapshot: Arc<Mutex<VisualizerSnapshot>>,
    thread: Option<JoinHandle<()>>,
}

impl VisualizerEngine {
    pub fn start(on_battery: bool, battery_saver: bool) -> Self {
        let (cmd_tx, cmd_rx) = bounded::<VisCmd>(16);
        let (events_tx, events_rx) = bounded::<VisualizerSnapshot>(16);
        let snapshot = Arc::new(Mutex::new(VisualizerSnapshot::default()));
        let worker_snapshot = Arc::clone(&snapshot);

        let thread = thread::Builder::new()
            .name("slate-wasapi-fft".to_string())
            .spawn(move || {
                visualizer_worker(
                    cmd_rx,
                    events_tx,
                    worker_snapshot,
                    on_battery,
                    battery_saver,
                );
            })
            .expect("failed to spawn slate-wasapi-fft thread");

        Self {
            cmd_tx,
            events_rx,
            snapshot,
            thread: Some(thread),
        }
    }

    pub fn set_power_state(&self, on_battery: bool, battery_saver: bool) {
        let _ = self.cmd_tx.try_send(VisCmd::Power {
            on_battery,
            battery_saver,
        });
    }

    pub fn set_fullscreen_hidden(&self, hidden: bool) {
        let _ = self.cmd_tx.try_send(VisCmd::FullscreenHidden(hidden));
    }

    pub fn set_decay(&self, decay: VisualizerDecay) {
        let _ = self.cmd_tx.try_send(VisCmd::Decay(decay));
    }

    pub fn snapshot(&self) -> VisualizerSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn events(&self) -> &Receiver<VisualizerSnapshot> {
        &self.events_rx
    }
}

impl Drop for VisualizerEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(VisCmd::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn bind_meter(enumerator: &IMMDeviceEnumerator) -> (Option<IAudioMeterInformation>, String) {
    let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }) else {
        return (None, "No Output Device".to_string());
    };
    let name = read_device_friendly_name(&device);
    let meter = unsafe { device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) }.ok();
    (meter, name)
}

fn publish_snapshot(
    shared: &Arc<Mutex<VisualizerSnapshot>>,
    events_tx: &Sender<VisualizerSnapshot>,
    snap: VisualizerSnapshot,
) {
    *shared.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
    let _ = events_tx.try_send(snap);
}

fn visualizer_worker(
    cmd_rx: Receiver<VisCmd>,
    events_tx: Sender<VisualizerSnapshot>,
    shared: Arc<Mutex<VisualizerSnapshot>>,
    mut on_battery: bool,
    mut battery_saver: bool,
) {
    // `_com` declared first so it drops LAST after every COM object.
    let _com = ComInitGuard::init_mta();

    let enumerator: Option<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok();
    let device_changed = Arc::new(AtomicBool::new(false));
    let _enum_guard = enumerator.as_ref().and_then(|e| {
        let client: IMMNotificationClient =
            RenderDeviceNotify::new(Arc::clone(&device_changed)).into();
        EnumeratorNotifyGuard::register(e.clone(), client).ok()
    });

    let (mut meter, mut device_name) = enumerator
        .as_ref()
        .map(bind_meter)
        .unwrap_or((None, "Audio Unavailable".to_string()));

    let mut sm = VisualizerStateMachine::new(VisualizerMode::Idle);
    let mut analyzer = SpectrumAnalyzer::new(48_000);
    let mut capture: Option<ActiveLoopback> = None;
    let mut mono_buf = Vec::<f32>::with_capacity(4096);
    let mut fullscreen_hidden = false;
    let mut last_published_mode: Option<VisualizerMode> = None;
    let mut last_published_loopback = false;
    let mut last_published_device = String::new();
    let mut last_published_sample_rate = 0u32;
    let start = Instant::now();

    loop {
        let now_secs = start.elapsed().as_secs_f64();

        if device_changed.swap(false, Ordering::AcqRel) {
            // Rebind cleanly on default output change.
            capture = None;
            meter = None;
            if let Some(ref e) = enumerator {
                let (m, name) = bind_meter(e);
                meter = m;
                device_name = name;
            }
            analyzer.reset();
        }

        let mut peak = 0.0f32;
        if fullscreen_hidden {
            // Strict zero-idle: stop & drop loopback and do NOT poll meter.
            if capture.take().is_some() {
                analyzer.reset();
            }
            sm.update(now_secs, 0.0, on_battery, battery_saver, true);
        } else if sm.should_capture_loopback() {
            if capture.is_none()
                && let Some(ref e) = enumerator
                && let Ok(opened) = ActiveLoopback::open(e)
            {
                analyzer.set_sample_rate(opened.format.sample_rate);
                capture = Some(opened);
            }

            if let Some(ref cap) = capture {
                match cap.drain_mono(&mut mono_buf) {
                    Ok(pkt_peak) => {
                        peak = pkt_peak;
                        if !mono_buf.is_empty() {
                            let _ = analyzer.push_samples(&mono_buf);
                        } else {
                            // WASAPI loopback may omit packets during silence; decay bars smoothly.
                            analyzer.decay_step();
                        }
                    }
                    Err(invalidated) => {
                        capture = None;
                        if invalidated {
                            device_changed.store(true, Ordering::Release);
                        }
                    }
                }
            }

            // If packet stream was quiet, check meter peak once so active streams on odd
            // Bluetooth/virtual endpoints don't prematurely trip Idle.
            if peak < VIS_PEAK_THRESHOLD
                && let Some(ref m) = meter
                && let Ok(meter_peak) = unsafe { m.GetPeakValue() }
                && meter_peak.is_finite()
                && meter_peak > peak
            {
                peak = meter_peak;
            }

            let next_mode = sm.update(now_secs, peak, on_battery, battery_saver, false);
            if !next_mode.captures_loopback() {
                // Entered Idle -> stop & drop IAudioClient / IAudioCaptureClient immediately!
                capture = None;
                analyzer.reset();
            }
        } else {
            // Idle mode: loopback MUST stay dropped; only poll lightweight meter at 250 ms.
            if capture.take().is_some() {
                analyzer.reset();
            }
            if let Some(ref m) = meter
                && let Ok(meter_peak) = unsafe { m.GetPeakValue() }
                && meter_peak.is_finite()
            {
                peak = meter_peak.max(0.0);
            } else if meter.is_none()
                && let Some(ref e) = enumerator
            {
                let (m, name) = bind_meter(e);
                meter = m;
                device_name = name;
            }
            let next_mode = sm.update(now_secs, peak, on_battery, battery_saver, false);
            if next_mode.captures_loopback()
                && let Some(ref e) = enumerator
                && let Ok(opened) = ActiveLoopback::open(e)
            {
                analyzer.set_sample_rate(opened.format.sample_rate);
                capture = Some(opened);
            }
        }

        let cur_mode = sm.mode();
        let cur_loopback = capture.is_some();
        let cur_sr = analyzer.sample_rate();
        let should_publish = cur_mode.captures_loopback()
            || last_published_mode != Some(cur_mode)
            || last_published_loopback != cur_loopback
            || last_published_device != device_name
            || last_published_sample_rate != cur_sr;

        if should_publish {
            last_published_mode = Some(cur_mode);
            last_published_loopback = cur_loopback;
            if last_published_device != device_name {
                last_published_device.clone_from(&device_name);
            }
            last_published_sample_rate = cur_sr;
            let snap = VisualizerSnapshot {
                mode: cur_mode,
                bands: *analyzer.current_levels(),
                peak,
                loopback_active: cur_loopback,
                device_name: device_name.clone(),
                sample_rate: cur_sr,
                target_fps: cur_mode.target_fps(),
            };
            publish_snapshot(&shared, &events_tx, snap);
        }

        if cur_mode == VisualizerMode::Suspended {
            // Strict zero-wakeup park while hidden or user-disabled (0 wakeups/sec).
            match cmd_rx.recv() {
                Ok(VisCmd::Power {
                    on_battery: bat,
                    battery_saver: saver,
                }) => {
                    on_battery = bat;
                    battery_saver = saver;
                }
                Ok(VisCmd::FullscreenHidden(hidden)) => {
                    fullscreen_hidden = hidden;
                }
                Ok(VisCmd::Decay(decay)) => {
                    analyzer.set_decay(decay);
                }
                Ok(VisCmd::Shutdown) | Err(_) => break,
            }
            continue;
        }

        let wait = match cur_mode {
            VisualizerMode::Suspended => unreachable!(),
            VisualizerMode::Idle => IDLE_METER_POLL_INTERVAL,
            VisualizerMode::Active => Duration::from_millis(40), // 25 FPS
            VisualizerMode::Economy => Duration::from_millis(67), // ~15 FPS
        };

        match cmd_rx.recv_timeout(wait) {
            Ok(VisCmd::Power {
                on_battery: bat,
                battery_saver: saver,
            }) => {
                on_battery = bat;
                battery_saver = saver;
            }
            Ok(VisCmd::FullscreenHidden(hidden)) => {
                fullscreen_hidden = hidden;
            }
            Ok(VisCmd::Decay(decay)) => {
                analyzer.set_decay(decay);
            }
            Ok(VisCmd::Shutdown) => break,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }

    drop(capture);
    drop(meter);
    drop(_enum_guard);
    drop(enumerator);
}
