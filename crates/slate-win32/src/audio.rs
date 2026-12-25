//! Native Core Audio backend (`IMMDeviceEnumerator`, `IAudioEndpointVolume`,
//! endpoint/volume COM notifications, and `IPolicyConfig` output switching).
//! Replaces legacy `Win7AudioPlugin`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use crossbeam_channel::{Receiver, Sender, bounded};
use slate_core::AudioEndpointState;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, WAVEFORMATEX, eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, STGM_READ};
use windows::core::{GUID, HRESULT, HSTRING, PCWSTR, interface, implement};

use crate::{ComInitGuard, OwnedCoTaskMem, pwstr_to_string};

/// Windows 10/11 `CPolicyConfigClient` CLSID.
const CLSID_POLICY_CONFIG_CLIENT: GUID =
    GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// Context GUID stamped on our own volume/mute mutations.
const SLATE_AUDIO_EVENT_CTX: GUID =
    GUID::from_u128(0x51a7e000_0002_4b12_9e22_74c15f90a201);

/// Undocumented Windows 10/11 `IPolicyConfig` interface (`SetDefaultEndpoint` = vtable slot 13).
#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: windows::core::IUnknown {
    unsafe fn get_mix_format(
        &self,
        device_id: PCWSTR,
        format: *mut *mut WAVEFORMATEX,
    ) -> HRESULT;
    unsafe fn get_device_format(
        &self,
        device_id: PCWSTR,
        default: i32,
        format: *mut *mut WAVEFORMATEX,
    ) -> HRESULT;
    unsafe fn reset_device_format(&self, device_id: PCWSTR) -> HRESULT;
    unsafe fn set_device_format(
        &self,
        device_id: PCWSTR,
        endpoint_format: *const WAVEFORMATEX,
        mix_format: *const WAVEFORMATEX,
    ) -> HRESULT;
    unsafe fn get_processing_period(
        &self,
        device_id: PCWSTR,
        default: i32,
        default_period: *mut i64,
        min_period: *mut i64,
    ) -> HRESULT;
    unsafe fn set_processing_period(
        &self,
        device_id: PCWSTR,
        default_period: *const i64,
    ) -> HRESULT;
    unsafe fn get_share_mode(&self, device_id: PCWSTR, mode: *mut c_void) -> HRESULT;
    unsafe fn set_share_mode(&self, device_id: PCWSTR, mode: *const c_void) -> HRESULT;
    unsafe fn get_property_value(
        &self,
        device_id: PCWSTR,
        key: *const c_void,
        value: *mut PROPVARIANT,
    ) -> HRESULT;
    unsafe fn set_property_value(
        &self,
        device_id: PCWSTR,
        key: *const c_void,
        value: *const PROPVARIANT,
    ) -> HRESULT;
    unsafe fn set_default_endpoint(&self, device_id: PCWSTR, role: ERole) -> HRESULT;
    unsafe fn set_endpoint_visibility(&self, device_id: PCWSTR, visible: i32) -> HRESULT;
}

/// RAII wrapper around `PROPVARIANT` ensuring `PropVariantClear` on drop.
struct OwnedPropVariant(PROPVARIANT);

impl Drop for OwnedPropVariant {
    fn drop(&mut self) {
        // SAFETY: `self.0` is an initialized `PROPVARIANT`.
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

/// RAII guard for `RegisterEndpointNotificationCallback` / `UnregisterEndpointNotificationCallback`.
pub(crate) struct EnumeratorNotifyGuard {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl EnumeratorNotifyGuard {
    pub(crate) fn register(
        enumerator: IMMDeviceEnumerator,
        client: IMMNotificationClient,
    ) -> Result<Self> {
        // SAFETY: `client` implements `IMMNotificationClient` and stays alive until `Drop`.
        unsafe {
            enumerator
                .RegisterEndpointNotificationCallback(&client)
                .context("RegisterEndpointNotificationCallback")?;
        }
        Ok(Self { enumerator, client })
    }
}

impl Drop for EnumeratorNotifyGuard {
    fn drop(&mut self) {
        // SAFETY: matches successful registration in `register`.
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.client) };
    }
}

/// RAII guard for `IAudioEndpointVolume::RegisterControlChangeNotify`.
struct VolumeNotifyGuard {
    volume: IAudioEndpointVolume,
    callback: IAudioEndpointVolumeCallback,
}

impl VolumeNotifyGuard {
    fn register(
        volume: IAudioEndpointVolume,
        callback: IAudioEndpointVolumeCallback,
    ) -> Result<Self> {
        // SAFETY: `callback` implements `IAudioEndpointVolumeCallback` and stays alive until `Drop`.
        unsafe {
            volume
                .RegisterControlChangeNotify(&callback)
                .context("RegisterControlChangeNotify")?;
        }
        Ok(Self { volume, callback })
    }
}

impl Drop for VolumeNotifyGuard {
    fn drop(&mut self) {
        // SAFETY: matches successful registration in `register`.
        let _ = unsafe { self.volume.UnregisterControlChangeNotify(&self.callback) };
    }
}

/// Shared COM callback notifying when the default render endpoint changes.
#[implement(IMMNotificationClient)]
pub(crate) struct RenderDeviceNotify {
    changed: Arc<AtomicBool>,
    wake_tx: Option<Sender<AudioCmd>>,
}

impl RenderDeviceNotify {
    pub(crate) fn new(changed: Arc<AtomicBool>) -> Self {
        Self {
            changed,
            wake_tx: None,
        }
    }

    fn with_wake(changed: Arc<AtomicBool>, wake_tx: Sender<AudioCmd>) -> Self {
        Self {
            changed,
            wake_tx: Some(wake_tx),
        }
    }

    fn signal(&self) {
        self.changed.store(true, Ordering::Release);
        if let Some(tx) = &self.wake_tx {
            let _ = tx.try_send(AudioCmd::Refresh);
        }
    }
}

impl IMMNotificationClient_Impl for RenderDeviceNotify_Impl {
    fn OnDeviceStateChanged(&self, _pwstrdeviceid: &PCWSTR, _dwnewstate: DEVICE_STATE) -> windows::core::Result<()> {
        self.signal();
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.signal();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.signal();
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && (role == eConsole || role == eMultimedia) {
            self.signal();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &windows::Win32::Foundation::PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// COM callback invoked directly by Windows when endpoint volume or mute changes.
#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback {
    state: Arc<Mutex<AudioEndpointState>>,
    events_tx: Sender<AudioEndpointState>,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if pnotify.is_null() {
            return Ok(());
        }
        // SAFETY: Core Audio passes a valid pointer for the duration of `OnNotify`.
        let data = unsafe { &*pnotify };
        // Ignore self-originated notifications; our command handler already emitted the snapshot.
        if data.guidEventContext == SLATE_AUDIO_EVENT_CTX {
            return Ok(());
        }
        let next_vol = data.fMasterVolume.clamp(0.0, 1.0);
        let next_muted = data.bMuted.as_bool();
        let snapshot = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if (guard.volume - next_vol).abs() <= 1e-4 && guard.muted == next_muted {
                return Ok(());
            }
            guard.volume = next_vol;
            guard.muted = next_muted;
            guard.clone()
        };
        let _ = self.events_tx.try_send(snapshot);
        Ok(())
    }
}

/// Reads the COM endpoint ID string from an `IMMDevice` with RAII `CoTaskMemFree`.
pub(crate) fn device_id_string(device: &IMMDevice) -> Result<String> {
    // SAFETY: `GetId` allocates a NUL-terminated UTF-16 string with `CoTaskMemAlloc`.
    let pwstr = unsafe { device.GetId().context("IMMDevice::GetId")? };
    let _owned = OwnedCoTaskMem(pwstr.0.cast());
    Ok(unsafe { pwstr_to_string(pwstr.0) })
}

/// Reads `PKEY_Device_FriendlyName` from an `IMMDevice` with RAII `PROPVARIANT` and `CoTaskMemFree`.
pub(crate) fn read_device_friendly_name(device: &IMMDevice) -> String {
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return "Unknown Device".to_string();
    };
    let Ok(prop) = (unsafe { store.GetValue(&PKEY_Device_FriendlyName) }) else {
        return "Unknown Device".to_string();
    };
    let prop = OwnedPropVariant(prop);
    let Ok(pwstr) = (unsafe { PropVariantToStringAlloc(&prop.0) }) else {
        return "Unknown Device".to_string();
    };
    let _owned = OwnedCoTaskMem(pwstr.0.cast());
    let name = unsafe { pwstr_to_string(pwstr.0) };
    if name.trim().is_empty() {
        "Unknown Device".to_string()
    } else {
        name.trim().to_string()
    }
}

enum AudioCmd {
    Refresh,
    ChangeVolume {
        delta: f32,
        reply: Sender<Result<AudioEndpointState>>,
    },
    ToggleMute {
        reply: Sender<Result<AudioEndpointState>>,
    },
    ListDevices {
        reply: Sender<Result<Vec<(String, String)>>>,
    },
    CycleOutputDevice {
        reply: Sender<Result<AudioEndpointState>>,
    },
    Shutdown,
}

/// Safe handle to the Core Audio worker thread with RAII shutdown.
pub struct AudioController {
    cmd_tx: Sender<AudioCmd>,
    events_rx: Receiver<AudioEndpointState>,
    state: Arc<Mutex<AudioEndpointState>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioController {
    pub fn start() -> Result<Self> {
        let (cmd_tx, cmd_rx) = bounded::<AudioCmd>(32);
        let (events_tx, events_rx) = bounded::<AudioEndpointState>(32);
        let state = Arc::new(Mutex::new(AudioEndpointState::default()));
        let (ready_tx, ready_rx) = bounded::<Result<()>>(1);

        let worker_state = Arc::clone(&state);
        let worker_cmd_tx = cmd_tx.clone();
        let thread = thread::Builder::new()
            .name("slate-core-audio".to_string())
            .spawn(move || {
                audio_worker(cmd_rx, worker_cmd_tx, events_tx, worker_state, ready_tx);
            })
            .context("failed to spawn slate-core-audio thread")?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                let _ = cmd_tx.send(AudioCmd::Shutdown);
                let _ = thread.join();
                return Err(err);
            }
            Err(_) => {
                let _ = cmd_tx.send(AudioCmd::Shutdown);
                let _ = thread.join();
                bail!("Core Audio worker timed out during initialization");
            }
        }

        Ok(Self {
            cmd_tx,
            events_rx,
            state,
            thread: Some(thread),
        })
    }

    pub fn state(&self) -> AudioEndpointState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn events(&self) -> &Receiver<AudioEndpointState> {
        &self.events_rx
    }

    pub fn change_volume(&self, delta: f32) -> Result<AudioEndpointState> {
        let (tx, rx) = bounded(1);
        self.cmd_tx
            .send(AudioCmd::ChangeVolume { delta, reply: tx })
            .context("Core Audio worker stopped")?;
        rx.recv_timeout(Duration::from_secs(2))
            .context("change_volume timed out")?
    }

    pub fn toggle_mute(&self) -> Result<AudioEndpointState> {
        let (tx, rx) = bounded(1);
        self.cmd_tx
            .send(AudioCmd::ToggleMute { reply: tx })
            .context("Core Audio worker stopped")?;
        rx.recv_timeout(Duration::from_secs(2))
            .context("toggle_mute timed out")?
    }

    pub fn list_output_devices(&self) -> Result<Vec<(String, String)>> {
        let (tx, rx) = bounded(1);
        self.cmd_tx
            .send(AudioCmd::ListDevices { reply: tx })
            .context("Core Audio worker stopped")?;
        rx.recv_timeout(Duration::from_secs(2))
            .context("list_output_devices timed out")?
    }

    pub fn cycle_output_device(&self) -> Result<AudioEndpointState> {
        let (tx, rx) = bounded(1);
        self.cmd_tx
            .send(AudioCmd::CycleOutputDevice { reply: tx })
            .context("Core Audio worker stopped")?;
        rx.recv_timeout(Duration::from_secs(3))
            .context("cycle_output_device timed out")?
    }
}

impl Drop for AudioController {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AudioCmd::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct BoundEndpoint {
    device_id: String,
    device_name: String,
    volume: IAudioEndpointVolume,
    _notify_guard: Option<VolumeNotifyGuard>,
}

fn bind_default_endpoint(
    enumerator: &IMMDeviceEnumerator,
    shared_state: &Arc<Mutex<AudioEndpointState>>,
    events_tx: &Sender<AudioEndpointState>,
) -> Result<(BoundEndpoint, AudioEndpointState)> {
    // SAFETY: `enumerator` is initialized on the current MTA thread.
    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("GetDefaultAudioEndpoint")?
    };
    let device_id = device_id_string(&device)?;
    let device_name = read_device_friendly_name(&device);
    let volume: IAudioEndpointVolume = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioEndpointVolume)")?
    };
    let level = unsafe {
        volume
            .GetMasterVolumeLevelScalar()
            .context("GetMasterVolumeLevelScalar")?
    }
    .clamp(0.0, 1.0);
    let muted = unsafe { volume.GetMute().context("GetMute")?.as_bool() };

    let snap = AudioEndpointState {
        volume: level,
        muted,
        device_name: device_name.clone(),
        device_id: device_id.clone(),
    };
    *shared_state.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();

    let cb: IAudioEndpointVolumeCallback = VolumeCallback {
        state: Arc::clone(shared_state),
        events_tx: events_tx.clone(),
    }
    .into();
    let notify_guard = VolumeNotifyGuard::register(volume.clone(), cb).ok();

    Ok((
        BoundEndpoint {
            device_id,
            device_name,
            volume,
            _notify_guard: notify_guard,
        },
        snap,
    ))
}

fn enumerate_render_devices(enumerator: &IMMDeviceEnumerator) -> Result<Vec<(String, String)>> {
    // SAFETY: `enumerator` is valid on this MTA thread.
    let collection = unsafe {
        enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .context("EnumAudioEndpoints")?
    };
    let count = unsafe { collection.GetCount().context("IMMDeviceCollection::GetCount")? };
    let mut devices = Vec::with_capacity(count as usize);
    for idx in 0..count {
        if let Ok(dev) = unsafe { collection.Item(idx) }
            && let Ok(id) = device_id_string(&dev)
        {
            let name = read_device_friendly_name(&dev);
            devices.push((id, name));
        }
    }
    Ok(devices)
}

fn set_default_render_endpoint(device_id: &str) -> Result<()> {
    // SAFETY: `IPolicyConfig` vtable matches Windows 10/11 `{F8679F50-...}` layout.
    let policy: IPolicyConfig =
        unsafe { CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }
            .context("IPolicyConfig COM interface unavailable on this system")?;
    let id_w = HSTRING::from(device_id);
    for role in [eConsole, eMultimedia, eCommunications] {
        let hr = unsafe { policy.set_default_endpoint(PCWSTR(id_w.as_ptr()), role) };
        if hr.is_err() {
            bail!("IPolicyConfig::SetDefaultEndpoint failed (HRESULT 0x{:08X})", hr.0 as u32);
        }
    }
    Ok(())
}

fn read_bound_state(bound: &BoundEndpoint) -> Result<AudioEndpointState> {
    let level = unsafe {
        bound
            .volume
            .GetMasterVolumeLevelScalar()
            .context("GetMasterVolumeLevelScalar")?
    }
    .clamp(0.0, 1.0);
    let muted = unsafe { bound.volume.GetMute().context("GetMute")?.as_bool() };
    Ok(AudioEndpointState {
        volume: level,
        muted,
        device_name: bound.device_name.clone(),
        device_id: bound.device_id.clone(),
    })
}

fn audio_worker(
    cmd_rx: Receiver<AudioCmd>,
    cmd_tx: Sender<AudioCmd>,
    events_tx: Sender<AudioEndpointState>,
    shared_state: Arc<Mutex<AudioEndpointState>>,
    ready_tx: Sender<Result<()>>,
) {
    // `_com` declared first so it drops LAST after every COM object and guard.
    let _com = ComInitGuard::init_mta();

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(err) => {
                let _ = ready_tx.send(Err(anyhow::anyhow!(
                    "CoCreateInstance(MMDeviceEnumerator) failed: {err}"
                )));
                return;
            }
        };

    let device_changed = Arc::new(AtomicBool::new(false));
    let notify_client: IMMNotificationClient =
        RenderDeviceNotify::with_wake(Arc::clone(&device_changed), cmd_tx).into();
    let _enum_guard = EnumeratorNotifyGuard::register(enumerator.clone(), notify_client).ok();

    let mut bound: Option<BoundEndpoint> =
        match bind_default_endpoint(&enumerator, &shared_state, &events_tx) {
            Ok((ep, snap)) => {
                let _ = events_tx.try_send(snap);
                Some(ep)
            }
            Err(_) => None,
        };

    let _ = ready_tx.send(Ok(()));

    let rebind = |bound: &mut Option<BoundEndpoint>| -> Result<AudioEndpointState> {
        *bound = None;
        let (ep, snap) = bind_default_endpoint(&enumerator, &shared_state, &events_tx)?;
        *bound = Some(ep);
        let _ = events_tx.try_send(snap.clone());
        Ok(snap)
    };

    loop {
        let cmd = match cmd_rx.recv() {
            Ok(c) => c,
            Err(_) => break,
        };

        if device_changed.swap(false, Ordering::AcqRel) {
            let _ = rebind(&mut bound);
        }

        match cmd {
            AudioCmd::Refresh => {
                let snap = if let Some(ref b) = bound {
                    read_bound_state(b).ok()
                } else {
                    None
                };
                match snap {
                    Some(s) => {
                        let changed = {
                            let mut guard = shared_state.lock().unwrap_or_else(|e| e.into_inner());
                            let same = (guard.volume - s.volume).abs() <= 1e-4
                                && guard.muted == s.muted
                                && guard.device_name == s.device_name
                                && guard.device_id == s.device_id;
                            if same {
                                false
                            } else {
                                *guard = s.clone();
                                true
                            }
                        };
                        if changed {
                            let _ = events_tx.try_send(s);
                        }
                    }
                    None => {
                        let _ = rebind(&mut bound);
                    }
                }
            }
            AudioCmd::ChangeVolume { delta, reply } => {
                let res = (|| {
                    if bound.is_none() {
                        rebind(&mut bound)?;
                    }
                    let b = bound.as_ref().context("no active render audio endpoint")?;
                    let cur = unsafe {
                        b.volume
                            .GetMasterVolumeLevelScalar()
                            .context("GetMasterVolumeLevelScalar")?
                    };
                    let next = (cur + delta).clamp(0.0, 1.0);
                    unsafe {
                        b.volume
                            .SetMasterVolumeLevelScalar(next, &SLATE_AUDIO_EVENT_CTX)
                            .context("SetMasterVolumeLevelScalar")?;
                    }
                    let snap = read_bound_state(b)?;
                    *shared_state.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
                    let _ = events_tx.try_send(snap.clone());
                    Ok(snap)
                })();
                let _ = reply.send(res);
            }
            AudioCmd::ToggleMute { reply } => {
                let res = (|| {
                    if bound.is_none() {
                        rebind(&mut bound)?;
                    }
                    let b = bound.as_ref().context("no active render audio endpoint")?;
                    let cur = unsafe { b.volume.GetMute().context("GetMute")?.as_bool() };
                    unsafe {
                        b.volume
                            .SetMute(!cur, &SLATE_AUDIO_EVENT_CTX)
                            .context("SetMute")?;
                    }
                    let snap = read_bound_state(b)?;
                    *shared_state.lock().unwrap_or_else(|e| e.into_inner()) = snap.clone();
                    let _ = events_tx.try_send(snap.clone());
                    Ok(snap)
                })();
                let _ = reply.send(res);
            }
            AudioCmd::ListDevices { reply } => {
                let _ = reply.send(enumerate_render_devices(&enumerator));
            }
            AudioCmd::CycleOutputDevice { reply } => {
                let res = (|| {
                    let devices = enumerate_render_devices(&enumerator)?;
                    if devices.len() < 2 {
                        bail!("only {} active audio output device available", devices.len());
                    }
                    let current_id = bound
                        .as_ref()
                        .map(|b| b.device_id.as_str())
                        .unwrap_or("");
                    let cur_idx = devices
                        .iter()
                        .position(|(id, _)| id.eq_ignore_ascii_case(current_id))
                        .unwrap_or(0);
                    let (next_id, _next_name) = &devices[(cur_idx + 1) % devices.len()];
                    set_default_render_endpoint(next_id)?;
                    device_changed.store(false, Ordering::Release);
                    rebind(&mut bound)
                })();
                let _ = reply.send(res);
            }
            AudioCmd::Shutdown => break,
        }
    }

    drop(bound);
    drop(_enum_guard);
    drop(enumerator);
}
