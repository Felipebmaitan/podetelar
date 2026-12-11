//! Shared output-only WebRTC rendering. Gain ownership survives device recovery.
use anyhow::{Result, ensure};
use livekit::{prelude::RemoteAudioTrack, rtc_engine::lk_runtime::LkRuntime};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use webrtc_sys::audio_device_controller::{
    SharedPtr,
    ffi::{AudioDeviceController, output_only_audit},
};

#[cfg(windows)]
#[path = "native_output/windows_output.rs"]
mod windows_output;

struct Device {
    instance_id: u64,
    controller: SharedPtr<AudioDeviceController>,
    users: usize,
    acquired: bool,
    rendering: bool,
    route: Option<String>,
    next_check: Instant,
    refresh_generation: u64,
    query_in_flight: Option<u64>,
    last_mix: u64,
    progress: Instant,
    recoveries: u64,
    failures: u64,
    route_changes: u64,
    held_until: Option<Instant>,
    test_route: Option<(String, Instant)>,
    #[cfg(windows)]
    converted: Option<windows_output::Output>,
    #[cfg(windows)]
    test_platform_failure: bool,
    _runtime: Arc<LkRuntime>,
}
static DEVICE: Mutex<Option<Device>> = Mutex::new(None);
static NEXT_DEVICE_INSTANCE: AtomicU64 = AtomicU64::new(1);

enum RefreshPlan {
    Cached(bool),
    Apply(u64, u64, Result<Option<String>>),
    QueryDefault(u64, u64),
}

impl Device {
    fn synthetic(&mut self) {
        #[cfg(windows)]
        self.stop_conversion();
        self.controller.set_adm_playout_enabled(false);
        // InitPlayout failures can leave the proxy's logical playing flag false.
        // Keep receive decoding alive while Windows has no usable endpoint.
        if !self.controller.playout_is_initialized() {
            self.controller.init_playout();
        }
        self.controller.start_playout();
        self.rendering = false;
    }

    #[cfg(windows)]
    fn stop_conversion(&mut self) {
        if let Some(output) = self.converted.take() {
            // Detach the producer before dropping the pipeline. WebRTC keeps
            // pulling decoded frames into its synthetic output while we retry.
            unsafe { self.controller.set_windows_output(std::ptr::null_mut()) };
            drop(output);
        }
    }

    fn started(&mut self, route: String) {
        if self.route.as_ref().is_some_and(|old| old != &route) {
            self.route_changes += 1;
        }
        self.route = Some(route);
        self.rendering = true;
        self.recoveries += 1;
        self.last_mix = output_only_audit().mix_calls;
        self.progress = Instant::now();
    }

    fn plan_refresh(&mut self, now: Instant) -> RefreshPlan {
        if now < self.next_check {
            return RefreshPlan::Cached(self.rendering);
        }
        if self.held_until.is_some_and(|until| now < until) {
            self.next_check = now + Duration::from_millis(500);
            self.refresh_generation = self.refresh_generation.wrapping_add(1);
            return RefreshPlan::Apply(self.instance_id, self.refresh_generation, Ok(None));
        }
        if let Some((route, until)) = &self.test_route {
            if now < *until {
                self.next_check = now + Duration::from_millis(500);
                self.refresh_generation = self.refresh_generation.wrapping_add(1);
                return RefreshPlan::Apply(
                    self.instance_id,
                    self.refresh_generation,
                    Ok(Some(route.clone())),
                );
            }
            self.test_route = None;
        }
        if self.query_in_flight.is_some() {
            return RefreshPlan::Cached(self.rendering);
        }
        self.next_check = now + Duration::from_millis(500);
        self.refresh_generation = self.refresh_generation.wrapping_add(1);
        let generation = self.refresh_generation;
        self.query_in_flight = Some(generation);
        RefreshPlan::QueryDefault(self.instance_id, generation)
    }

    fn apply_refresh(
        &mut self,
        now: Instant,
        instance_id: u64,
        generation: u64,
        route: Result<Option<String>>,
    ) -> bool {
        if self.instance_id != instance_id {
            return self.rendering;
        }
        if self.query_in_flight == Some(generation) {
            self.query_in_flight = None;
        }
        if self.refresh_generation != generation {
            return self.rendering;
        }
        let mix = output_only_audit().mix_calls;
        if mix != self.last_mix {
            self.last_mix = mix;
            self.progress = now;
        }
        let route = match route {
            Ok(route) => route,
            Err(_) => self.active_route(),
        };
        #[cfg(windows)]
        if let Some(output) = self.converted.as_mut() {
            if let Some(route) = route
                .as_ref()
                .filter(|route| route.as_str() == output.route())
                && let Some(playing) = output.poll(now)
            {
                if playing && !self.rendering {
                    self.started(route.clone());
                }
                self.rendering = playing;
                return playing;
            }
            self.synthetic();
        }
        let same_output = self.rendering && route == self.route;
        if same_output && now.duration_since(self.progress) < Duration::from_secs(3) {
            return true;
        }
        if self.rendering {
            self.synthetic();
        }
        let Some(route) = route else {
            self.route = None;
            return false;
        };
        #[cfg(windows)]
        if same_output && self.start_conversion(&route) {
            // The direct renderer stopped requesting frames on this endpoint.
            // Give the converted output a chance before retrying the same ADM.
            return false;
        }
        if self.start_platform(&route) {
            self.started(route);
            return true;
        }
        self.failures += 1;
        self.synthetic();
        #[cfg(windows)]
        self.start_conversion(&route);
        false
    }

    fn start_platform(&mut self, route: &str) -> bool {
        #[cfg(windows)]
        if self.test_platform_failure {
            return false;
        }
        if !self.acquired {
            self.acquired = self.controller.acquire_platform_adm();
            if !self.acquired {
                return false;
            }
        }
        // Select only this process's output. No Windows default setting changes.
        self.controller.stop_playout();
        // macOS ADM exposes its system-default output as "default", while the
        // CoreAudio UID is retained separately here to notice route changes.
        #[cfg(target_os = "macos")]
        let selection = if route.starts_with("default:") {
            "default".to_owned()
        } else {
            route.to_owned()
        };
        #[cfg(not(target_os = "macos"))]
        let selection = route.to_owned();
        let selected = self.controller.set_playout_device_by_guid(selection);
        self.controller.set_adm_playout_enabled(selected);
        selected && self.controller.init_playout() && self.controller.start_playout()
    }

    #[cfg(windows)]
    fn start_conversion(&mut self, route: &str) -> bool {
        let Ok(output) = windows_output::Output::start(route) else {
            return false;
        };
        // GStreamer owns a reference here and the SDK takes its own. Only the
        // synthetic ADM sends data to this appsrc, in 10 ms post-mixer blocks.
        unsafe { self.controller.set_windows_output(output.appsrc()) };
        self.converted = Some(output);
        true
    }

    fn converted(&self) -> bool {
        #[cfg(windows)]
        {
            self.converted.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    fn active_route(&self) -> Option<String> {
        #[cfg(windows)]
        if let Some(output) = &self.converted {
            return Some(output.route().to_owned());
        }
        self.route.clone()
    }
}

#[cfg(windows)]
fn default_route() -> Result<Option<String>> {
    use windows::{
        Win32::{
            Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender},
            System::Com::{
                CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
                CoUninitialize,
            },
        },
        core::HRESULT,
    };
    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }
    let _com = match unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() } {
        Ok(()) => Some(Com),
        Err(error) if error.code() == HRESULT(0x80010106_u32 as i32) => None,
        Err(error) => return Err(error.into()),
    };
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let endpoint = match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) } {
        Ok(endpoint) => endpoint,
        Err(error) if error.code() == HRESULT(0x80070490_u32 as i32) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let id = unsafe { endpoint.GetId()? };
    let route = unsafe { id.to_string() };
    unsafe {
        CoTaskMemFree(Some(id.0.cast()));
    }
    Ok(Some(route?))
}
#[cfg(target_os = "macos")]
fn default_route() -> Result<Option<String>> {
    Ok(
        crate::macos::default_output_uid_within(Duration::from_secs(2))?
            .map(|uid| format!("default:{uid}")),
    )
}
#[cfg(not(any(windows, target_os = "macos")))]
fn default_route() -> Result<Option<String>> {
    Ok(None)
}

pub fn audit() -> serde_json::Value {
    let device = DEVICE.lock().ok();
    let active = device.as_ref().and_then(|slot| slot.as_ref());
    let audit = output_only_audit();
    serde_json::json!({
        "enabled": true, "blockedInputOperations":audit.blocked_input_operations,
        "platformOutputStarts":audit.platform_output_starts,"platformOutputStops":audit.platform_output_stops,
        "mixCalls":audit.mix_calls,
        "outputDelayMs":(audit.output_delay_ms >= 0).then_some(audit.output_delay_ms),
        "outputUsers":active.map_or(0, |d|d.users), "rendering":active.is_some_and(|d|d.rendering),
        "convertedOutput":active.is_some_and(Device::converted),
        "outputStarts":active.map_or(0, |d|d.recoveries),"outputFailures":active.map_or(0,|d|d.failures),
        "routeChanges":active.map_or(0,|d|d.route_changes),
        "availableOutputs":active.map_or(0,|d|d.controller.playout_devices()),
        "recordingEnabled":active.is_some_and(|d|d.controller.adm_recording_enabled()),
        "recordingInitialized":active.is_some_and(|d|d.controller.recording_is_initialized()),
    })
}

struct QueryGuard {
    instance_id: u64,
    generation: u64,
    armed: bool,
}
impl Drop for QueryGuard {
    fn drop(&mut self) {
        if self.armed
            && let Ok(mut slot) = DEVICE.lock()
            && let Some(device) = slot.as_mut()
            && device.instance_id == self.instance_id
            && device.query_in_flight == Some(self.generation)
        {
            device.query_in_flight = None;
        }
    }
}

fn refresh_device() -> Result<bool> {
    let plan = {
        let mut slot = DEVICE
            .lock()
            .map_err(|_| anyhow::anyhow!("Audio device lock failed."))?;
        let Some(device) = slot.as_mut() else {
            return Ok(false);
        };
        device.plan_refresh(Instant::now())
    };
    let (instance_id, generation, route, mut guard) = match plan {
        RefreshPlan::Cached(rendering) => return Ok(rendering),
        RefreshPlan::Apply(instance_id, generation, route) => {
            (instance_id, generation, route, None)
        }
        RefreshPlan::QueryDefault(instance_id, generation) => {
            let guard = QueryGuard {
                instance_id,
                generation,
                armed: true,
            };
            (instance_id, generation, default_route(), Some(guard))
        }
    };
    let mut slot = DEVICE
        .lock()
        .map_err(|_| anyhow::anyhow!("Audio device lock failed."))?;
    let rendering = slot
        .as_mut()
        .is_some_and(|device| device.apply_refresh(Instant::now(), instance_id, generation, route));
    if let Some(guard) = guard.as_mut() {
        guard.armed = false;
    }
    Ok(rendering)
}

struct Lease;
impl Lease {
    fn acquire(track: &RemoteAudioTrack) -> Result<Self> {
        let started = {
            let mut slot = DEVICE
                .lock()
                .map_err(|_| anyhow::anyhow!("Audio device lock failed."))?;
            if let Some(device) = slot.as_mut() {
                device.users += 1;
                false
            } else {
                let runtime = LkRuntime::instance();
                let controller = track.rtc_track().native_audio_handle().output_device();
                ensure!(
                    !controller.is_null(),
                    "Audio output controller unavailable."
                );
                controller.set_adm_recording_enabled(false);
                let now = Instant::now();
                *slot = Some(Device {
                    instance_id: NEXT_DEVICE_INSTANCE.fetch_add(1, Ordering::Relaxed),
                    controller,
                    users: 1,
                    acquired: false,
                    rendering: false,
                    route: None,
                    next_check: now,
                    refresh_generation: 0,
                    query_in_flight: None,
                    last_mix: 0,
                    progress: now,
                    recoveries: 0,
                    failures: 0,
                    route_changes: 0,
                    held_until: None,
                    test_route: None,
                    #[cfg(windows)]
                    converted: None,
                    #[cfg(windows)]
                    test_platform_failure: false,
                    _runtime: runtime,
                });
                true
            }
        };
        let lease = Self;
        if started {
            let _ = refresh_device();
        }
        Ok(lease)
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut slot) = DEVICE.lock() {
            let Some(device) = slot.as_mut() else { return };
            device.users -= 1;
            if device.users == 0 {
                #[cfg(windows)]
                device.stop_conversion();
                device.controller.set_adm_playout_enabled(false);
                if device.acquired {
                    device.controller.release_platform_adm();
                }
                *slot = None;
            }
        }
    }
}
#[derive(PartialEq, Eq)]
pub enum OutputState {
    Playing,
    Waiting,
    Ended,
}
pub struct PlayingTrack {
    track: RemoteAudioTrack,
    generation: u64,
    _lease: Lease,
}
impl PlayingTrack {
    pub fn new(track: RemoteAudioTrack, generation: u64, percent: u32) -> Result<Option<Self>> {
        ensure!(generation != 0, "Remote audio mixer source unavailable.");
        // Reject a removed source before acquiring or restarting any device.
        if !track
            .rtc_track()
            .native_audio_handle()
            .set_playback_volume(generation, 0.0)
        {
            return Ok(None);
        }
        let lease = Lease::acquire(&track)?;
        let playing = Self {
            track,
            generation,
            _lease: lease,
        };
        // A source removed before this deferred task started is normal teardown.
        if !playing.set_volume(percent) {
            return Ok(None);
        }
        Ok(Some(playing))
    }
    fn set_volume(&self, percent: u32) -> bool {
        self.track
            .rtc_track()
            .native_audio_handle()
            .set_playback_volume(self.generation, percent.min(100) as f64 / 100.0)
    }
    pub fn refresh(&self, percent: u32) -> Result<OutputState> {
        if !self.set_volume(percent) {
            return Ok(OutputState::Ended);
        }
        Ok(if refresh_device()? {
            OutputState::Playing
        } else {
            OutputState::Waiting
        })
    }
}
impl Drop for PlayingTrack {
    fn drop(&mut self) {
        self.set_volume(0);
    }
}

// Explicit CLI qualification hooks. These affect this process's renderer only;
// they never change the user's Windows default or any other application's audio.
pub fn qualification_pause(seconds: u64) -> bool {
    {
        let Ok(mut slot) = DEVICE.lock() else {
            return false;
        };
        let Some(device) = slot.as_mut() else {
            return false;
        };
        device.held_until = Some(Instant::now() + Duration::from_secs(seconds.clamp(1, 10)));
        device.next_check = Instant::now();
    }
    let _ = refresh_device();
    true
}

pub fn qualification_fail_platform_start() -> bool {
    #[cfg(windows)]
    {
        let should_refresh = if let Ok(mut slot) = DEVICE.lock()
            && let Some(device) = slot.as_mut()
        {
            device.test_platform_failure = true;
            if device.converted.is_none() {
                device.synthetic();
                device.next_check = Instant::now();
                true
            } else {
                false
            }
        } else {
            return false;
        };
        if should_refresh {
            let _ = refresh_device();
        }
        true
    }
    #[cfg(not(windows))]
    false
}
pub fn qualification_switch(seconds: u64) -> bool {
    {
        let Ok(mut slot) = DEVICE.lock() else {
            return false;
        };
        let Some(device) = slot.as_mut() else {
            return false;
        };
        let route = (0..device.controller.playout_devices().max(0) as u16)
            .map(|i| device.controller.playout_device_guid(i))
            .find(|id| !id.is_empty() && Some(id) != device.route.as_ref());
        let Some(route) = route else { return false };
        device.test_route = Some((
            route,
            Instant::now() + Duration::from_secs(seconds.clamp(1, 10)),
        ));
        device.next_check = Instant::now();
    }
    let _ = refresh_device();
    true
}
