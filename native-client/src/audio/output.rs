//! The platform stream is !Send. Its owner waits for the handle to be dropped.
//! Device probes and endpoint change watchers run on that same thread, never in the render loop.
use rodio::cpal;
use rodio::cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rodio::dynamic_mixer::{self, DynamicMixer, DynamicMixerController};
use rodio::{Sink, Source};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

const COLD_RETRY: Duration = Duration::from_secs(1);
const MAX_COLD_RETRY: Duration = Duration::from_secs(30);
// Brief settle delay after unplug/hot-swap so the OS finishes tearing down the
// removed endpoint and promoting the replacement default before we reopen.
const REOPEN_SETTLE: Duration = Duration::from_millis(250);
// Bounded recovery backoff once at least one working device has been observed
// (`500ms -> 1s -> 2s` capped at `2s`, never permanently giving up).
const RECOVERY_RETRY: Duration = Duration::from_millis(500);
const MAX_RECOVERY_RETRY: Duration = Duration::from_secs(2);
const HEARTBEAT: Duration = Duration::from_millis(250);
// Five missed callbacks tolerate scheduler jitter and slow device startup.
const STALLED: Duration = Duration::from_millis(5 * HEARTBEAT.as_millis() as u64);
// A freshly opened stream must render callbacks and survive this window (or advance
// sink progress) before we treat it as established and allow fast REOPEN_SETTLE again.
const ESTABLISHED_AGE: Duration = Duration::from_millis(500);
// Bounded deadline for an audio driver open probe so a hung backend never sticks forever.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
// Fallback polling cadence for backends without push notifications (or if COM init fails).
const DEVICE_POLL_INTERVAL: Duration = Duration::from_millis(1500);
// Bounded proactive reopen attempts after a hot-swap during silence so the next sound
// plays immediately without polling forever when no audio hardware remains attached.
const MAX_SILENT_HOT_REOPENS: u8 = 3;

#[derive(Clone)]
struct OutputHandle {
    mixer: Weak<DynamicMixerController<f32>>,
}

impl OutputHandle {
    fn play_raw<S>(&self, source: S) -> Result<(), &'static str>
    where
        S: Source<Item = f32> + Send + 'static,
    {
        let mixer = self.mixer.upgrade().ok_or("audio output stream closed")?;
        mixer.add(source);
        Ok(())
    }
}

/// Thread-safe, multi-producer one-shot wakeup signal for the `dmrun-audio-out` worker.
#[derive(Default)]
struct WakeSignal {
    fired: Mutex<bool>,
    cv: Condvar,
}

impl WakeSignal {
    fn notify(&self) {
        if let Ok(mut fired) = self.fired.lock() {
            *fired = true;
            self.cv.notify_all();
        }
    }

    /// Waits until notified or `timeout` elapses. Returns `true` if notified.
    fn wait_timeout(&self, timeout: Duration) -> bool {
        let Ok(fired) = self.fired.lock() else {
            return true;
        };
        if *fired {
            return true;
        }
        match self.cv.wait_timeout(fired, timeout) {
            Ok((guard, _)) => *guard,
            Err(_) => true,
        }
    }
}

struct ShutdownSignal(Arc<WakeSignal>);

impl Drop for ShutdownSignal {
    fn drop(&mut self) {
        self.0.notify();
    }
}

/// RAII guard on the `dmrun-audio-out` worker thread that marks `worker_exited`
/// even if the thread terminates via an unexpected panic unwind.
struct WorkerExitGuard {
    exited: Arc<AtomicBool>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.exited.store(true, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamConfigKey {
    channels: u16,
    sample_rate: u32,
    sample_format: cpal::SampleFormat,
}

impl StreamConfigKey {
    fn from_supported(cfg: &cpal::SupportedStreamConfig) -> Self {
        Self {
            channels: cfg.channels(),
            sample_rate: cfg.sample_rate().0,
            sample_format: cfg.sample_format(),
        }
    }
}

fn catch_cpal<T, F>(context: &str, f: F) -> Result<T, String>
where
    F: FnOnce() -> T,
{
    std::panic::catch_unwind(AssertUnwindSafe(f)).map_err(|payload| {
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        tracing::warn!("Caught panic in audio backend ({context}): {msg}");
        format!("{context} panicked: {msg}")
    })
}

fn safe_device_name(device: &cpal::Device) -> Option<String> {
    catch_cpal("device.name", || device.name().ok())
        .ok()
        .flatten()
}

fn build_typed_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut mixer_rx: DynamicMixer<f32>,
    rendered: Arc<AtomicU64>,
    stream_errored: Arc<AtomicBool>,
    wake: Arc<WakeSignal>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    device.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| {
            rendered.fetch_add(1, Ordering::Relaxed);
            for sample in data.iter_mut() {
                *sample = mixer_rx
                    .next()
                    .map(T::from_sample)
                    .unwrap_or(T::EQUILIBRIUM);
            }
        },
        move |err| {
            tracing::warn!("Audio output stream error: {err}");
            stream_errored.store(true, Ordering::Release);
            wake.notify();
        },
        None,
    )
}

fn build_output_stream_with_format(
    device: &cpal::Device,
    format: cpal::SupportedStreamConfig,
    rendered: Arc<AtomicU64>,
    stream_errored: Arc<AtomicBool>,
    wake: Arc<WakeSignal>,
) -> Result<(Arc<DynamicMixerController<f32>>, cpal::Stream), cpal::BuildStreamError> {
    let (mixer_tx, mixer_rx) =
        dynamic_mixer::mixer::<f32>(format.channels(), format.sample_rate().0);
    let config = format.config();
    let stream = match format.sample_format() {
        cpal::SampleFormat::F32 => {
            build_typed_stream::<f32>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::F64 => {
            build_typed_stream::<f64>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::I8 => {
            build_typed_stream::<i8>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::I16 => {
            build_typed_stream::<i16>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::I32 => {
            build_typed_stream::<i32>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::I64 => {
            build_typed_stream::<i64>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::U8 => {
            build_typed_stream::<u8>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::U16 => {
            build_typed_stream::<u16>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::U32 => {
            build_typed_stream::<u32>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        cpal::SampleFormat::U64 => {
            build_typed_stream::<u64>(device, &config, mixer_rx, rendered, stream_errored, wake)
        }
        _ => return Err(cpal::BuildStreamError::StreamConfigNotSupported),
    }?;
    Ok((mixer_tx, stream))
}

fn supported_output_formats(device: &cpal::Device) -> Result<Vec<cpal::SupportedStreamConfig>, String> {
    const HZ_44100: cpal::SampleRate = cpal::SampleRate(44_100);

    let mut supported: Vec<_> = catch_cpal("supported_output_configs", || {
        device.supported_output_configs().map(Iterator::collect::<Vec<_>>)
    })?
    .map_err(|e| format!("supported_output_configs failed: {e}"))?;
    supported.sort_by(|a, b| b.cmp_default_heuristics(a));

    let mut formats = Vec::with_capacity(supported.len() * 3);
    for sf in supported {
        let max_rate = sf.max_sample_rate();
        let min_rate = sf.min_sample_rate();
        formats.push(sf.with_max_sample_rate());
        if HZ_44100 < max_rate && HZ_44100 > min_rate {
            formats.push(sf.with_sample_rate(HZ_44100));
        }
        formats.push(sf.with_sample_rate(min_rate));
    }
    Ok(formats)
}

fn try_open_output_stream(
    device: &cpal::Device,
    rendered: Arc<AtomicU64>,
    stream_errored: Arc<AtomicBool>,
    wake: Arc<WakeSignal>,
) -> Result<(Arc<DynamicMixerController<f32>>, cpal::Stream, StreamConfigKey), String> {
    let default_config = catch_cpal("default_output_config", || device.default_output_config())?
        .map_err(|e| format!("default_output_config failed: {e}"))?;
    let default_key = StreamConfigKey::from_supported(&default_config);

    let first_attempt = catch_cpal("build_output_stream", || {
        build_output_stream_with_format(
            device,
            default_config,
            Arc::clone(&rendered),
            Arc::clone(&stream_errored),
            Arc::clone(&wake),
        )
    });

    let (mixer, stream) = match first_attempt {
        Ok(Ok(pair)) => pair,
        Ok(Err(original_err)) => {
            let formats = supported_output_formats(device)?;
            let mut opened = None;
            for format in formats {
                match catch_cpal("build_output_stream(fallback)", || {
                    build_output_stream_with_format(
                        device,
                        format,
                        Arc::clone(&rendered),
                        Arc::clone(&stream_errored),
                        Arc::clone(&wake),
                    )
                }) {
                    Ok(Ok(pair)) => {
                        opened = Some(pair);
                        break;
                    }
                    Ok(Err(_)) | Err(_) => continue,
                }
            }
            opened.ok_or_else(|| format!("build_output_stream failed: {original_err}"))?
        }
        Err(panic_err) => return Err(panic_err),
    };

    if let Err(err) = catch_cpal("stream.play", || stream.play())
        .and_then(|res| res.map_err(|e| format!("stream.play failed: {e}")))
    {
        let _ = catch_cpal("drop unplayed output stream", move || drop(stream));
        return Err(err);
    }

    Ok((mixer, stream, default_key))
}

#[cfg(target_os = "windows")]
#[allow(dead_code, non_snake_case, unsafe_op_in_unsafe_fn)]
mod wasapi_watch {
    use super::WakeSignal;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE};
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator,
        IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, eConsole,
        eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize,
    };
    use windows_core::{IUnknown, PCWSTR, PWSTR, Result as WinResult, implement};

    /// Initializes COM in MTA on the audio worker thread so MMDevApi callbacks
    /// fire directly on Windows RPC threads without requiring a Win32 message pump.
    pub(super) struct ComGuard {
        should_uninit: bool,
    }

    impl ComGuard {
        pub(super) fn init_mta() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                Ok(Self {
                    should_uninit: true,
                })
            } else if hr == RPC_E_CHANGED_MODE {
                Ok(Self {
                    should_uninit: false,
                })
            } else {
                Err(format!("CoInitializeEx failed (0x{:08x})", hr.0 as u32))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct CoTaskPwstr(PWSTR);

    impl Drop for CoTaskPwstr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(Some(self.0.as_ptr().cast())) };
            }
        }
    }

    fn device_id(device: &IMMDevice) -> Option<String> {
        let raw = unsafe { device.GetId() }.ok()?;
        let guard = CoTaskPwstr(raw);
        if guard.0.is_null() {
            return None;
        }
        unsafe { guard.0.to_string() }.ok()
    }

    fn pcwstr_to_option(ptr: &PCWSTR) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        unsafe { ptr.to_string() }.ok()
    }

    fn default_render_id(enumerator: &IMMDeviceEnumerator, role: ERole) -> Option<String> {
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }.ok()?;
        device_id(&device)
    }

    fn default_render_state_active(enumerator: &IMMDeviceEnumerator, role: ERole) -> bool {
        let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, role) }) else {
            return false;
        };
        matches!(unsafe { device.GetState() }, Ok(state) if state == DEVICE_STATE_ACTIVE)
    }

    #[implement(IMMNotificationClient)]
    struct EndpointNotifier {
        opened_console_id: Option<String>,
        opened_multimedia_id: Option<String>,
        device_changed: Arc<AtomicBool>,
        wake: Arc<WakeSignal>,
    }

    impl EndpointNotifier {
        fn trigger(&self, reason: &str) {
            if !self.device_changed.swap(true, Ordering::AcqRel) {
                tracing::info!("WASAPI audio endpoint change detected ({reason})");
            }
            self.wake.notify();
        }

        fn matches_opened(&self, id: &Option<String>) -> bool {
            let Some(id) = id.as_deref() else {
                return false;
            };
            self.opened_console_id.as_deref() == Some(id)
                || self.opened_multimedia_id.as_deref() == Some(id)
        }
    }

    impl IMMNotificationClient_Impl for EndpointNotifier_Impl {
        fn OnDeviceStateChanged(
            &self,
            pwstrdeviceid: &PCWSTR,
            dwnewstate: DEVICE_STATE,
        ) -> WinResult<()> {
            if dwnewstate != DEVICE_STATE_ACTIVE {
                let id = pcwstr_to_option(pwstrdeviceid);
                if self.matches_opened(&id) {
                    self.trigger("active output endpoint no longer active");
                }
            }
            Ok(())
        }

        fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            Ok(())
        }

        fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> WinResult<()> {
            let id = pcwstr_to_option(pwstrdeviceid);
            if self.matches_opened(&id) {
                self.trigger("active output endpoint removed");
            }
            Ok(())
        }

        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            pwstrdefaultdeviceid: &PCWSTR,
        ) -> WinResult<()> {
            if flow != eRender {
                return Ok(());
            }
            let new_id = pcwstr_to_option(pwstrdefaultdeviceid);
            let changed = if role == eConsole {
                new_id != self.opened_console_id
            } else if role == eMultimedia {
                new_id != self.opened_multimedia_id
            } else {
                false
            };
            if changed {
                self.trigger("default render endpoint changed");
            }
            Ok(())
        }

        fn OnPropertyValueChanged(
            &self,
            _pwstrdeviceid: &PCWSTR,
            _key: &PROPERTYKEY,
        ) -> WinResult<()> {
            Ok(())
        }
    }

    pub(super) struct EndpointWatcher {
        enumerator: IMMDeviceEnumerator,
        client: IMMNotificationClient,
        opened_console_id: Option<String>,
        opened_multimedia_id: Option<String>,
        // Declared last so COM uninitializes strictly after `enumerator` and `client` drop.
        _com: ComGuard,
    }

    impl EndpointWatcher {
        pub(super) fn start(
            device_changed: Arc<AtomicBool>,
            wake: Arc<WakeSignal>,
        ) -> Result<Self, String> {
            let com = ComGuard::init_mta()?;
            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None::<&IUnknown>, CLSCTX_ALL) }
                    .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?;

            let opened_console_id = default_render_id(&enumerator, eConsole);
            let opened_multimedia_id = default_render_id(&enumerator, eMultimedia);

            let client: IMMNotificationClient = EndpointNotifier {
                opened_console_id: opened_console_id.clone(),
                opened_multimedia_id: opened_multimedia_id.clone(),
                device_changed,
                wake,
            }
            .into();

            unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }
                .map_err(|e| format!("RegisterEndpointNotificationCallback failed: {e}"))?;

            Ok(Self {
                enumerator,
                client,
                opened_console_id,
                opened_multimedia_id,
                _com: com,
            })
        }

        /// Fallback verification of default render endpoint IDs and active state in
        /// case a driver failed to deliver a push notification.
        pub(super) fn has_changed(&self) -> bool {
            let current_console = default_render_id(&self.enumerator, eConsole);
            let current_multimedia = default_render_id(&self.enumerator, eMultimedia);
            if current_console != self.opened_console_id
                || current_multimedia != self.opened_multimedia_id
            {
                return true;
            }
            if self.opened_console_id.is_some()
                && !default_render_state_active(&self.enumerator, eConsole)
            {
                return true;
            }
            false
        }
    }

    impl Drop for EndpointWatcher {
        fn drop(&mut self) {
            let _ = unsafe {
                self.enumerator
                    .UnregisterEndpointNotificationCallback(&self.client)
            };
        }
    }
}

fn poll_device_changed(
    host: &cpal::Host,
    opened_name: &Option<String>,
    #[allow(unused_variables)] opened_default_config: StreamConfigKey,
    #[cfg(target_os = "windows")] wasapi_watcher: Option<&wasapi_watch::EndpointWatcher>,
) -> bool {
    #[cfg(target_os = "windows")]
    {
        if let Some(watcher) = wasapi_watcher {
            match catch_cpal("WASAPI watcher poll", || watcher.has_changed()) {
                Ok(true) => {
                    tracing::info!(
                        "Default Windows audio render endpoint changed or became inactive"
                    );
                    return true;
                }
                Ok(false) => {}
                Err(_) => return true,
            }
        }
        let current_dev = match catch_cpal("default_output_device", || host.default_output_device())
        {
            Ok(Some(dev)) => dev,
            Ok(None) => {
                tracing::info!("Default audio output device disappeared");
                return true;
            }
            Err(_) => return true,
        };
        if wasapi_watcher.is_none() {
            let current_name = safe_device_name(&current_dev);
            if current_name != *opened_name {
                tracing::info!(
                    "Default audio output device changed: {:?} -> {:?}",
                    opened_name.as_deref().unwrap_or("<none>"),
                    current_name.as_deref().unwrap_or("<none>")
                );
                return true;
            }
        }
        match catch_cpal("default_output_config", || current_dev.default_output_config()) {
            Ok(Ok(cfg)) => {
                let current_key = StreamConfigKey::from_supported(&cfg);
                if current_key != opened_default_config {
                    tracing::info!(
                        "Default audio output format changed: {:?} -> {:?}",
                        opened_default_config,
                        current_key
                    );
                    return true;
                }
            }
            Ok(Err(cpal::DefaultStreamConfigError::DeviceNotAvailable)) => {
                tracing::info!("Default audio output device became unavailable");
                return true;
            }
            Ok(Err(_)) => {}
            Err(_) => return true,
        }
        false
    }

    #[cfg(not(target_os = "windows"))]
    {
        let current_name = match catch_cpal("default_output_device", || host.default_output_device())
        {
            Ok(Some(dev)) => safe_device_name(&dev),
            Ok(None) => None,
            Err(_) => return true,
        };
        if current_name != *opened_name {
            tracing::info!(
                "Default audio output device changed: {:?} -> {:?}",
                opened_name.as_deref().unwrap_or("<none>"),
                current_name.as_deref().unwrap_or("<none>")
            );
            return true;
        }
        false
    }
}

struct Active {
    handle: OutputHandle,
    device_changed: Arc<AtomicBool>,
    stream_errored: Arc<AtomicBool>,
    worker_exited: Arc<AtomicBool>,
    rendered: Arc<AtomicU64>,
    opened_at: Instant,
    _shutdown: ShutdownSignal,
}

impl Active {
    fn loss_reason(&self) -> Option<&'static str> {
        if self.stream_errored.load(Ordering::Acquire) {
            Some("audio output stream error")
        } else if self.device_changed.load(Ordering::Acquire) {
            Some("default output device changed")
        } else if self.worker_exited.load(Ordering::Acquire) {
            Some("audio worker thread exited")
        } else {
            None
        }
    }
}

type Opening = mpsc::Receiver<Result<Active, String>>;

fn open() -> Opening {
    let (tx, rx) = mpsc::channel();
    let worker = tx.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("dmrun-audio-out".to_string())
        .spawn(move || {
            let device_changed = Arc::new(AtomicBool::new(false));
            let stream_errored = Arc::new(AtomicBool::new(false));
            let worker_exited = Arc::new(AtomicBool::new(false));
            let rendered = Arc::new(AtomicU64::new(0));
            let wake = Arc::new(WakeSignal::default());
            let _exit_guard = WorkerExitGuard {
                exited: Arc::clone(&worker_exited),
            };

            // On Windows, initialize COM (MTA) and register MMDevApi endpoint change
            // notifications BEFORE opening the CPAL stream so swaps during open are
            // caught immediately and COM uninitializes strictly after `stream`/`device` drop.
            #[cfg(target_os = "windows")]
            let wasapi_watcher = match catch_cpal("WASAPI endpoint watcher start", || {
                wasapi_watch::EndpointWatcher::start(
                    Arc::clone(&device_changed),
                    Arc::clone(&wake),
                )
            }) {
                Ok(Ok(watcher)) => Some(watcher),
                Ok(Err(err)) => {
                    tracing::debug!(
                        "WASAPI endpoint notifier unavailable ({err}); using poll fallback"
                    );
                    None
                }
                Err(panic_msg) => {
                    tracing::warn!(
                        "WASAPI endpoint notifier failed ({panic_msg}); using poll fallback"
                    );
                    None
                }
            };

            let host = match catch_cpal("default_host", cpal::default_host) {
                Ok(host) => host,
                Err(err) => {
                    let _ = worker.send(Err(err));
                    return;
                }
            };

            let device =
                match catch_cpal("default_output_device", || host.default_output_device()) {
                    Ok(Some(device)) => device,
                    Ok(None) => {
                        let _ = worker.send(Err("no default audio output device".to_string()));
                        return;
                    }
                    Err(err) => {
                        let _ = worker.send(Err(err));
                        return;
                    }
                };

            let opened_name = safe_device_name(&device);
            let opened_stream = try_open_output_stream(
                &device,
                Arc::clone(&rendered),
                Arc::clone(&stream_errored),
                Arc::clone(&wake),
            );

            match opened_stream {
                Ok((mixer, stream, opened_default_config)) => {
                    if device_changed.load(Ordering::Acquire)
                        || stream_errored.load(Ordering::Acquire)
                    {
                        let _ = catch_cpal("drop stale output stream", move || drop(stream));
                        let _ = catch_cpal("drop stale output device", move || drop(device));
                        let _ = worker.send(Err(
                            "audio output device changed during stream open".to_string(),
                        ));
                        return;
                    }

                    let handle = OutputHandle {
                        mixer: Arc::downgrade(&mixer),
                    };
                    if worker
                        .send(Ok(Active {
                            handle,
                            device_changed: Arc::clone(&device_changed),
                            stream_errored: Arc::clone(&stream_errored),
                            worker_exited: Arc::clone(&worker_exited),
                            rendered: Arc::clone(&rendered),
                            opened_at: Instant::now(),
                            _shutdown: ShutdownSignal(Arc::clone(&wake)),
                        }))
                        .is_ok()
                    {
                        let _mixer = mixer;
                        while !wake.wait_timeout(DEVICE_POLL_INTERVAL) {
                            if stream_errored.load(Ordering::Acquire)
                                || device_changed.load(Ordering::Acquire)
                            {
                                break;
                            }
                            if poll_device_changed(
                                &host,
                                &opened_name,
                                opened_default_config,
                                #[cfg(target_os = "windows")]
                                wasapi_watcher.as_ref(),
                            ) {
                                device_changed.store(true, Ordering::Release);
                                break;
                            }
                        }
                    }
                    // Release `_stream` and `device` inside `catch_unwind` before
                    // `wasapi_watcher` unregisters COM and calls `CoUninitialize`.
                    let _ = catch_cpal("drop output stream", move || drop(stream));
                    let _ = catch_cpal("drop output device", move || drop(device));
                }
                Err(error) => {
                    let _ = catch_cpal("drop failed output device", move || drop(device));
                    let _ = worker.send(Err(format!(
                        "default output device {:?} unavailable: {error}",
                        opened_name.as_deref().unwrap_or("<unnamed>")
                    )));
                }
            }
        })
    {
        let _ = tx.send(Err(error.to_string()));
    }
    rx
}

pub(super) struct Output {
    active: Option<Active>,
    opening: Option<(Opening, Instant)>,
    retry_at: Instant,
    backoff: Duration,
    /// True once at least one stream has been opened in this process; switches
    /// retry backoff from cold (1s..30s) to fast recovery (500ms..2s).
    had_working_device: bool,
    /// True once the current `active` stream has proven healthy (consumed sink
    /// progress, or rendered callbacks for >= `ESTABLISHED_AGE`).
    established: bool,
    /// Remaining proactive reopen attempts after a live stream is lost so an
    /// unmuted client recovers during silence before the next sound arrives.
    silent_reopen_attempts: u8,
    progress: Arc<AtomicU64>,
    observed: u64,
    last_progress: Instant,
}

impl Output {
    fn idle(now: Instant) -> Self {
        Self {
            active: None,
            opening: None,
            retry_at: now,
            backoff: COLD_RETRY,
            had_working_device: false,
            established: false,
            silent_reopen_attempts: 0,
            progress: Arc::default(),
            observed: 0,
            last_progress: now,
        }
    }

    pub(super) fn new() -> Self {
        let now = Instant::now();
        let mut out = Self::idle(now);
        // Never block window startup waiting on slow/VM audio driver enumeration;
        // `poll()` attaches the stream as soon as the background probe completes.
        out.opening = Some((open(), now));
        out
    }

    pub(super) fn ready(&self) -> bool {
        self.active.is_some()
    }

    /// True while a recently lost device still has bounded proactive reopen attempts
    /// remaining so an unmuted client recovers during silence before the next sound plays.
    pub(super) fn needs_hot_reopen(&self) -> bool {
        self.active.is_none() && self.silent_reopen_attempts > 0
    }

    fn complete(&mut self, result: Result<Active, String>, now: Instant) {
        self.opening = None;
        match result {
            Ok(device) => {
                if let Some(reason) = device.loss_reason() {
                    drop(device);
                    self.had_working_device = true;
                    self.established = false;
                    self.failed(reason, now);
                    return;
                }
                self.active = Some(device);
                self.had_working_device = true;
                self.established = false;
                self.silent_reopen_attempts = 0;
                self.last_progress = now;
                self.progress = Arc::default();
                self.observed = 0;
            }
            Err(reason) => self.failed(&reason, now),
        }
    }

    fn failed(&mut self, reason: &str, now: Instant) {
        let max_retry = if self.had_working_device {
            MAX_RECOVERY_RETRY
        } else {
            MAX_COLD_RETRY
        };
        let delay = self.backoff.min(max_retry);
        tracing::warn!(
            "Audio output unavailable: {reason}. Next retry in {:?}",
            delay
        );
        self.active = None;
        self.opening = None;
        self.established = false;
        self.retry_at = now + delay;
        self.backoff = (delay * 2).min(max_retry);
    }

    // Wait a short settle delay after losing an established stream so OS teardown
    // finishes switching default endpoints before reopening. If the replacement
    // dies before proving healthy, fall through to exponential backoff (`500ms -> 1s -> 2s`).
    fn lost(&mut self, reason: &str, now: Instant) {
        self.had_working_device = true;
        if self.established {
            tracing::warn!(
                "Audio output lost: {reason}. Settling {:?} before reopen",
                REOPEN_SETTLE
            );
            self.active = None;
            self.established = false;
            self.retry_at = now + REOPEN_SETTLE;
            self.backoff = RECOVERY_RETRY;
            self.silent_reopen_attempts = MAX_SILENT_HOT_REOPENS;
        } else {
            self.silent_reopen_attempts = self.silent_reopen_attempts.max(1);
            self.failed(reason, now);
        }
    }

    /// True once per successful reopen. Stream errors, endpoint swaps, and worker exits
    /// drop the active stream unconditionally (even when `has_sinks == false`) so
    /// silence-window unplugs never leave a dead stream behind.
    pub(super) fn poll(&mut self, now: Instant, wanted: bool, has_sinks: bool) -> bool {
        if let Some(active) = &self.active {
            if let Some(reason) = active.loss_reason() {
                self.lost(reason, now);
                return false;
            }
            let progress = self.progress.load(Ordering::Relaxed);
            if self.observed != progress {
                self.observed = progress;
                self.last_progress = now;
                self.established = true;
                self.backoff = RECOVERY_RETRY;
            } else {
                if !self.established
                    && active.rendered.load(Ordering::Relaxed) > 0
                    && now.saturating_duration_since(active.opened_at) >= ESTABLISHED_AGE
                {
                    self.established = true;
                    self.backoff = RECOVERY_RETRY;
                }
                if !wanted || !has_sinks {
                    self.last_progress = now;
                } else if now.saturating_duration_since(self.last_progress) >= STALLED {
                    self.lost("device stopped consuming audio", now);
                }
            }
        } else if let Some((rx, started)) = &self.opening {
            match rx.try_recv() {
                Ok(result) => self.complete(result, now),
                Err(mpsc::TryRecvError::Empty) => {
                    if now.saturating_duration_since(*started) >= OPEN_TIMEOUT {
                        self.failed("audio device open timed out", now);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.failed("audio thread exited", now);
                }
            }
            return self.ready();
        } else if wanted && now >= self.retry_at {
            self.silent_reopen_attempts = self.silent_reopen_attempts.saturating_sub(1);
            self.opening = Some((open(), now));
        }
        false
    }

    pub(super) fn sink(&mut self) -> Option<Sink> {
        let device = self.active.as_ref()?;
        if let Some(reason) = device.loss_reason() {
            self.lost(reason, Instant::now());
            return None;
        }
        // Equivalent to Sink::try_new, observing the existing queue only.
        // No test tone, extra source, hardware enumeration or polling thread.
        let (sink, queue) = Sink::new_idle();
        let progress = Arc::clone(&self.progress);
        let source = queue.periodic_access(HEARTBEAT, move |_| {
            progress.fetch_add(1, Ordering::Relaxed);
        });
        if let Err(error) = device.handle.play_raw(source) {
            self.lost(error, Instant::now());
            return None;
        }
        Some(sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHandles {
        _mixer: Arc<DynamicMixerController<f32>>,
        device_changed: Arc<AtomicBool>,
        stream_errored: Arc<AtomicBool>,
        worker_exited: Arc<AtomicBool>,
        rendered: Arc<AtomicU64>,
        wake: Arc<WakeSignal>,
    }

    fn make_test_active(opened_at: Instant) -> (Active, TestHandles) {
        let (mixer, _rx) = dynamic_mixer::mixer::<f32>(2, 48_000);
        let device_changed = Arc::new(AtomicBool::new(false));
        let stream_errored = Arc::new(AtomicBool::new(false));
        let worker_exited = Arc::new(AtomicBool::new(false));
        let rendered = Arc::new(AtomicU64::new(0));
        let wake = Arc::new(WakeSignal::default());
        let active = Active {
            handle: OutputHandle {
                mixer: Arc::downgrade(&mixer),
            },
            device_changed: Arc::clone(&device_changed),
            stream_errored: Arc::clone(&stream_errored),
            worker_exited: Arc::clone(&worker_exited),
            rendered: Arc::clone(&rendered),
            opened_at,
            _shutdown: ShutdownSignal(Arc::clone(&wake)),
        };
        let handles = TestHandles {
            _mixer: mixer,
            device_changed,
            stream_errored,
            worker_exited,
            rendered,
            wake,
        };
        (active, handles)
    }

    fn attach_established(out: &mut Output, now: Instant) -> TestHandles {
        let (active, handles) = make_test_active(now);
        let (tx, rx) = mpsc::channel();
        out.opening = Some((rx, now));
        tx.send(Ok(active)).unwrap();
        assert!(out.poll(now, true, false));
        assert!(out.ready());
        handles.rendered.fetch_add(4, Ordering::Relaxed);
        // Survive ESTABLISHED_AGE so the stream is recognized as established.
        assert!(!out.poll(now + ESTABLISHED_AGE, false, false));
        assert!(out.established);
        handles
    }

    #[test]
    fn failed_device_probes_are_serialized_and_back_off_even_after_a_thread_exit() {
        let mut now = Instant::now();
        let mut out = Output::idle(now);
        for delay in [1, 2, 4, 8, 16, 30, 30] {
            let (tx, rx) = mpsc::channel();
            out.opening = Some((rx, now));
            assert!(!out.poll(now, true, false));
            assert!(out.opening.is_some());
            if delay != 2 {
                tx.send(Err("offline".into())).unwrap();
            }
            drop(tx);
            assert!(!out.poll(now, true, false));
            assert_eq!(out.retry_at, now + Duration::from_secs(delay));
            assert!(!out.poll(now, true, false));
            assert!(out.opening.is_none());
            now = out.retry_at;
            // Once the deadline passes an idle/muted client still does not probe.
            assert!(!out.poll(now, false, false));
            assert!(out.opening.is_none());
        }
    }

    #[test]
    fn stream_loss_settles_once_then_backs_off_bounded_at_two_seconds() {
        let mut now = Instant::now();
        let mut out = Output::idle(now);
        let _active = attach_established(&mut out, now);
        now += ESTABLISHED_AGE;

        // First loss on an established stream settles briefly (REOPEN_SETTLE) and arms 500ms recovery.
        out.lost("device removed", now);
        assert!(!out.ready());
        assert_eq!(out.retry_at, now + REOPEN_SETTLE);
        assert!(out.needs_hot_reopen());
        // Muted/unwanted client does not probe even after settle elapses.
        assert!(!out.poll(now + REOPEN_SETTLE, false, false));
        assert!(out.opening.is_none());

        // Subsequent failures before a replacement becomes established back off 500ms -> 1s -> 2s -> 2s.
        for expected_ms in [500u64, 1000, 2000, 2000] {
            let (tx, rx) = mpsc::channel();
            out.opening = Some((rx, now));
            tx.send(Err("still switching".into())).unwrap();
            assert!(!out.poll(now, true, false));
            assert_eq!(out.retry_at, now + Duration::from_millis(expected_ms));
            // Must not spin-loop before `retry_at`.
            assert!(!out.poll(now + Duration::from_millis(expected_ms - 1), true, false));
            assert!(out.opening.is_none());
            now = out.retry_at;
        }
    }

    #[test]
    fn opening_probe_times_out_and_backs_off() {
        let now = Instant::now();
        let mut out = Output::idle(now);
        let (_tx, rx) = mpsc::channel();
        out.opening = Some((rx, now));
        // Still pending before OPEN_TIMEOUT.
        assert!(!out.poll(now + OPEN_TIMEOUT - Duration::from_millis(1), true, false));
        assert!(out.opening.is_some());
        // At OPEN_TIMEOUT, clears the hung probe and schedules a backoff retry.
        let timed_out_at = now + OPEN_TIMEOUT;
        assert!(!out.poll(timed_out_at, true, false));
        assert!(out.opening.is_none());
        assert_eq!(out.retry_at, timed_out_at + COLD_RETRY);
    }

    #[test]
    fn stream_errored_immediately_transitions_to_lost_even_during_silence() {
        let now = Instant::now();
        let mut out = Output::idle(now);
        let handles = attach_established(&mut out, now);
        let unplug_at = now + ESTABLISHED_AGE + Duration::from_secs(1);

        handles.stream_errored.store(true, Ordering::Release);
        // `wanted = false`, `has_sinks = false` (silence window): must STILL drop active stream!
        assert!(!out.poll(unplug_at, false, false));
        assert!(!out.ready());
        assert!(handles.wake.wait_timeout(Duration::ZERO));
        assert_eq!(out.retry_at, unplug_at + REOPEN_SETTLE);
        assert!(out.needs_hot_reopen());
        // Does not spin before settle window completes.
        assert!(!out.poll(unplug_at + REOPEN_SETTLE - Duration::from_millis(1), true, false));
        assert!(out.opening.is_none());
    }

    #[test]
    fn worker_exited_drop_guard_recovers_from_panicked_worker_even_during_silence() {
        let now = Instant::now();
        let mut out = Output::idle(now);
        let handles = attach_established(&mut out, now);
        let panic_at = now + ESTABLISHED_AGE + Duration::from_secs(2);

        // Simulate a worker thread panicking while holding `WorkerExitGuard`.
        let exited_clone = Arc::clone(&handles.worker_exited);
        let _ = std::panic::catch_unwind(AssertUnwindSafe(move || {
            let _guard = WorkerExitGuard {
                exited: exited_clone,
            };
            panic!("simulated cpal OpenPropertyStore panic");
        }));
        assert!(handles.worker_exited.load(Ordering::Acquire));

        // Even with `has_sinks == false` and `wanted == false`, `Output::poll` detects the dead worker.
        assert!(!out.poll(panic_at, false, false));
        assert!(!out.ready());
        assert_eq!(out.retry_at, panic_at + REOPEN_SETTLE);
        assert!(out.needs_hot_reopen());

        // Recovery succeeds once a replacement stream completes.
        let (replacement, _rep_handles) = make_test_active(panic_at + REOPEN_SETTLE);
        let (tx, rx) = mpsc::channel();
        out.opening = Some((rx, panic_at + REOPEN_SETTLE));
        tx.send(Ok(replacement)).unwrap();
        assert!(out.poll(panic_at + REOPEN_SETTLE + Duration::from_millis(20), true, false));
        assert!(out.ready());
        assert!(!out.needs_hot_reopen());
    }

    #[test]
    fn device_changed_triggers_loss_and_proactive_reopen_during_silence() {
        let now = Instant::now();
        let mut out = Output::idle(now);
        let handles = attach_established(&mut out, now);
        let swap_at = now + ESTABLISHED_AGE + Duration::from_secs(3);

        handles.device_changed.store(true, Ordering::Release);
        // Silence window: `has_sinks == false`, `wanted == false`.
        assert!(!out.poll(swap_at, false, false));
        assert!(!out.ready());
        assert!(out.needs_hot_reopen());
        assert_eq!(out.retry_at, swap_at + REOPEN_SETTLE);

        // Replacement stream completes cleanly after settle delay.
        let (replacement, _rep_handles) = make_test_active(swap_at + REOPEN_SETTLE);
        let (tx, rx) = mpsc::channel();
        out.opening = Some((rx, swap_at + REOPEN_SETTLE));
        tx.send(Ok(replacement)).unwrap();
        assert!(out.poll(swap_at + REOPEN_SETTLE + Duration::from_millis(50), true, false));
        assert!(out.ready());
        assert!(out.sink().is_some());
    }

    #[test]
    fn silent_hot_reopen_attempts_are_bounded_when_no_device_remains() {
        let mut now = Instant::now();
        let mut out = Output::idle(now);
        let handles = attach_established(&mut out, now);
        now += ESTABLISHED_AGE + Duration::from_secs(1);

        handles.device_changed.store(true, Ordering::Release);
        assert!(!out.poll(now, false, false));
        assert!(out.needs_hot_reopen());

        for _ in 0..MAX_SILENT_HOT_REOPENS {
            now = out.retry_at;
            assert!(out.needs_hot_reopen());
            // Simulate a scheduled probe starting and failing offline.
            out.silent_reopen_attempts = out.silent_reopen_attempts.saturating_sub(1);
            let (tx, rx) = mpsc::channel();
            out.opening = Some((rx, now));
            tx.send(Err("no default audio output device".into())).unwrap();
            assert!(!out.poll(now, true, false));
        }
        assert!(!out.needs_hot_reopen());
        // Still recovers immediately once a sound cue sets `wanted = true` and a device returns.
        now = out.retry_at;
        let (replacement, _rep_handles) = make_test_active(now);
        let (tx, rx) = mpsc::channel();
        out.opening = Some((rx, now));
        tx.send(Ok(replacement)).unwrap();
        assert!(out.poll(now, true, false));
        assert!(out.ready());
    }

    #[test]
    fn catch_cpal_converts_panics_into_errors() {
        let err = catch_cpal("device.name", || -> String {
            panic!("could not open property store")
        })
        .unwrap_err();
        assert!(err.contains("device.name"));
        assert!(err.contains("could not open property store"));
    }

    #[test]
    fn sink_rejects_already_errored_active_stream_before_next_poll() {
        let now = Instant::now();
        let mut out = Output::idle(now);
        let handles = attach_established(&mut out, now);
        handles.stream_errored.store(true, Ordering::Release);
        assert!(out.sink().is_none());
        assert!(!out.ready());
        assert!(out.needs_hot_reopen());
    }
}
