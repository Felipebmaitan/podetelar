use crate::preview::{self, Frame, Latest};
pub use crate::quality::{Codec, Mode};
use crate::quality::{EncoderBudget, RateControl, ReinitializingBudget};
use crate::sources::{self, Source, Target};
use anyhow::{Context, Result, bail, ensure};
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::AppSink;
use livekit::webrtc::{
    video_frame::{EncodedFrameType, EncodedVideoCodec, EncodedVideoFrame},
    video_source::{VideoResolution, native::NativeVideoSource},
};
use serde::Serialize;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Serialize)]
pub struct Encoder {
    pub factory: String,
    pub label: String,
    pub codec: Codec,
}

pub fn encoders() -> Vec<Encoder> {
    [
        ("vtenc_h265_hw", "Apple VideoToolbox HEVC", Codec::H265),
        ("vtenc_h264_hw", "Apple VideoToolbox H.264", Codec::H264),
        ("nvd3d11av1enc", "NVIDIA NVENC AV1", Codec::Av1),
        ("amfav1enc", "AMD AMF AV1", Codec::Av1),
        ("nvd3d11h265enc", "NVIDIA NVENC HEVC", Codec::H265),
        ("amfh265enc", "AMD AMF HEVC", Codec::H265),
        ("nvd3d11h264enc", "NVIDIA NVENC H.264", Codec::H264),
        ("amfh264enc", "AMD AMF H.264", Codec::H264),
    ]
    .into_iter()
    .filter(|(factory, _, _)| gst::ElementFactory::find(factory).is_some())
    .map(|(factory, label, codec)| Encoder {
        factory: factory.into(),
        label: label.into(),
        codec,
    })
    .collect()
}

#[derive(Default, Clone, Serialize)]
pub struct Metrics {
    pub elapsed_seconds: f64,
    pub frames: u64,
    pub accepted: u64,
    pub bytes: u64,
    pub fps: f64,
    pub encoder_bitrate: u64,
    pub preview_frames: u64,
    pub requested_bitrate: u64,
    pub encoded_bps: u64,
    pub encoder_bitrate_changes: u64,
    pub congestion_bps: Option<u64>,
    pub capture_queue_frames: Option<u32>,
    pub encoder_queue_frames: Option<u32>,
}

/// A bounded local view of the existing camera capture. The presentation lease
/// expires even if the window stops drawing frames without a visibility event.
pub struct CameraFeed {
    sink: AppSink,
    requested_at: Arc<Mutex<Option<Instant>>>,
}

impl CameraFeed {
    fn new(pipeline: &gst::Pipeline) -> Result<Self> {
        let sink = pipeline
            .by_name("camera_view")
            .and_downcast::<AppSink>()
            .context("Missing local camera sink.")?;
        let requested_at = Arc::new(Mutex::new(None::<Instant>));
        let requested = requested_at.clone();
        pipeline
            .by_name("camera_view_gate")
            .and_then(|queue| queue.static_pad("sink"))
            .context("Missing local camera gate.")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if requested.lock().is_ok_and(|time| {
                    time.is_some_and(|time| time.elapsed() < Duration::from_millis(200))
                }) {
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            });
        Ok(Self { sink, requested_at })
    }

    pub fn next_sample(&self) -> Option<gst::Sample> {
        *self.requested_at.lock().ok()? = Some(Instant::now());
        self.sink.try_pull_sample(gst::ClockTime::ZERO)
    }
}

// Owns the native pipeline. Every return/error path transitions it to NULL.
pub struct Encoding {
    #[cfg(target_os = "macos")]
    _capture: Option<crate::macos::VideoCapture>,
    pipeline: gst::Pipeline,
    sink: AppSink,
    encoder: gst::Element,
    pub mode: Mode,
    codec: Codec,
    first: Option<gst::Sample>,
    epoch_us: i64,
    capture: Source,
    preview_sink: AppSink,
    screen_demand: Option<Arc<AtomicBool>>,
    raw_frame_seen: Arc<AtomicBool>,
    previews: Latest,
    pub camera_feed: Option<Arc<CameraFeed>>,
    rate: RateControl,
}

impl Drop for Encoding {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn nvenc_vbv_kbits(requested_bps: u64, fps: u32) -> u32 {
    requested_bps.div_ceil(u64::from(fps) * 1000) as u32
}

#[cfg(not(target_os = "macos"))]
fn gpu_frames(source: &Source, mode: Mode) -> String {
    let Mode {
        width, height, fps, ..
    } = mode;
    let output =
        format!("video/x-raw(memory:D3D11Memory),format=NV12,width={width},height={height}");
    let rate = format!("videorate drop-only=true max-rate={fps}");
    if matches!(source.target, Target::Window { .. } | Target::Monitor(_)) {
        // Fullscreen can change the capture dimensions while sharing. Fit each
        // new texture into the negotiated stream before retaining it for static scenes.
        format!(
            "d3d11convert add-borders=true ! {output},pixel-aspect-ratio=1/1,framerate={fps}/1 ! imagefreeze is-live=true allow-replace=true ! {rate} ! {output},framerate={fps}/1"
        )
    } else {
        let upload = if source.is_camera() {
            "d3d11upload ! "
        } else {
            ""
        };
        format!("{rate} ! {upload}d3d11convert ! {output},framerate={fps}/1")
    }
}

struct ValidationTracker {
    deadline: Duration,
    transient_since: Option<Instant>,
}

impl ValidationTracker {
    fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            transient_since: None,
        }
    }

    fn record_probe(
        &mut self,
        outcome: sources::Validation,
        probe_started: Instant,
        now: Instant,
    ) -> Result<()> {
        match outcome {
            sources::Validation::Valid => {
                self.check_deadline(now)?;
                self.transient_since = None;
                Ok(())
            }
            sources::Validation::Missing => {
                bail!("The capture source closed or disconnected.")
            }
            sources::Validation::TransientError => {
                self.transient_since.get_or_insert(probe_started);
                self.check_deadline(now)
            }
        }
    }

    fn check_deadline(&self, now: Instant) -> Result<()> {
        if self
            .transient_since
            .is_some_and(|since| now.saturating_duration_since(since) >= self.deadline)
        {
            bail!("The capture source could not be verified. Refresh sources and try again.");
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct ValidatorState {
    error: Option<String>,
    transient_since: Option<Instant>,
}

struct LiveValidator {
    #[cfg(target_os = "macos")]
    state: Arc<Mutex<ValidatorState>>,
    #[cfg(target_os = "macos")]
    cancel: Arc<AtomicBool>,
    #[cfg(target_os = "macos")]
    done: Arc<(Mutex<bool>, std::sync::Condvar)>,
    #[cfg(target_os = "macos")]
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(not(target_os = "macos"))]
    source: Source,
    #[cfg(not(target_os = "macos"))]
    tracker: ValidationTracker,
}

impl LiveValidator {
    const TRANSIENT_DEADLINE: Duration = Duration::from_secs(6);

    fn start(source: Source, stop: Arc<AtomicBool>) -> Result<Self> {
        #[cfg(target_os = "macos")]
        {
            let state = Arc::new(Mutex::new(ValidatorState::default()));
            let cancel = Arc::new(AtomicBool::new(false));
            let done = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
            let worker = if matches!(source.target, Target::Window { .. } | Target::Monitor(_)) {
                let state = state.clone();
                let cancel = cancel.clone();
                let done = done.clone();
                Some(
                    std::thread::Builder::new()
                        .name("podetelar-source-validate".into())
                        .spawn(move || {
                            let mut tracker = ValidationTracker::new(Self::TRANSIENT_DEADLINE);
                            let (lock, wake) = &*done;
                            loop {
                                let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                                if *guard
                                    || cancel.load(Ordering::Acquire)
                                    || stop.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                let (guard, _) = wake
                                    .wait_timeout(guard, Duration::from_millis(500))
                                    .unwrap_or_else(|p| p.into_inner());
                                if *guard
                                    || cancel.load(Ordering::Acquire)
                                    || stop.load(Ordering::Acquire)
                                {
                                    break;
                                }
                                drop(guard);
                                let probe_started = Instant::now();
                                let cancelled = || {
                                    cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire)
                                };
                                let outcome =
                                    sources::validate_live_cancellable(&source, Some(&cancelled));
                                if cancel.load(Ordering::Acquire) || stop.load(Ordering::Acquire) {
                                    break;
                                }
                                let result =
                                    tracker.record_probe(outcome, probe_started, Instant::now());
                                if let Ok(mut shared) = state.lock() {
                                    shared.transient_since = tracker.transient_since;
                                    if let Err(err) = result {
                                        shared.error = Some(err.to_string());
                                        break;
                                    }
                                } else if result.is_err() {
                                    break;
                                }
                            }
                        })
                        .context("Could not start capture source validation.")?,
                )
            } else {
                None
            };
            Ok(Self {
                state,
                cancel,
                done,
                worker,
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = stop;
            Ok(Self {
                source,
                tracker: ValidationTracker::new(Self::TRANSIENT_DEADLINE),
            })
        }
    }

    fn check(&mut self) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            {
                let shared = self
                    .state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Capture validation stopped."))?;
                if let Some(message) = shared.error.as_ref() {
                    bail!("{message}");
                }
                if shared
                    .transient_since
                    .is_some_and(|since| since.elapsed() >= Self::TRANSIENT_DEADLINE)
                {
                    bail!(
                        "The capture source could not be verified. Refresh sources and try again."
                    );
                }
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let now = Instant::now();
            self.tracker.record_probe(
                sources::validate_live_cancellable(&self.source, None),
                now,
                now,
            )
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for LiveValidator {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        let (lock, wake) = &*self.done;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Encoding {
    pub fn rate(&self) -> RateControl {
        self.rate.clone()
    }
    pub fn previews(&self) -> Latest {
        self.previews.clone()
    }
    pub fn codec(&self) -> Codec {
        self.codec
    }
    pub fn start(
        source: &Source,
        encoder: &Encoder,
        mode: Mode,
        stop: &AtomicBool,
    ) -> Result<Self> {
        Self::start_controlled(source, encoder, mode, stop, RateControl::new(mode.bitrate))
    }
    pub fn start_controlled(
        source: &Source,
        encoder: &Encoder,
        mode: Mode,
        stop: &AtomicBool,
        rate: RateControl,
    ) -> Result<Self> {
        Self::start_with_preview(
            source,
            encoder,
            mode,
            stop,
            rate,
            preview::Capture::new(),
            None,
        )
    }
    pub fn start_with_preview(
        source: &Source,
        encoder: &Encoder,
        mode: Mode,
        stop: &AtomicBool,
        rate: RateControl,
        preview: preview::Capture,
        screen_demand: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        ensure!(!stop.load(Ordering::Acquire), "Capture was cancelled.");
        ensure!(
            encoder.supports(mode),
            "This source mode is unavailable on the selected hardware encoder."
        );
        ensure!(
            sources::validate(source),
            "That capture source is no longer available. Refresh the list."
        );
        ensure!(
            encoders()
                .iter()
                .any(|candidate| candidate.factory == encoder.factory
                    && candidate.codec == encoder.codec),
            "The selected hardware encoder is unavailable."
        );
        let (media_type, profile, framing) = match encoder.codec {
            Codec::Av1 => (
                "video/x-av1",
                "main",
                "av1parse ! video/x-av1,stream-format=obu-stream,alignment=tu",
            ),
            Codec::H265 => (
                "video/x-h265",
                "main",
                "h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au",
            ),
            Codec::H264 => (
                "video/x-h264",
                if cfg!(target_os = "macos") {
                    "baseline"
                } else {
                    "constrained-baseline"
                },
                "h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au",
            ),
        };
        // Only allowlisted factory names and bounded numeric settings enter this pipeline.
        #[cfg(not(target_os = "macos"))]
        let frames = gpu_frames(source, mode);
        #[cfg(not(target_os = "macos"))]
        let camera_decode = match &source.target {
            #[cfg(windows)]
            Target::Camera(input)
                if input
                    .caps
                    .structure(0)
                    .is_some_and(|s| s.name() == "image/jpeg") =>
            {
                "jpegdec ! "
            }
            _ => "",
        };
        #[cfg(not(target_os = "macos"))]
        let camera_view = if source.is_camera() {
            " raw. ! queue name=camera_view_gate max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! d3d11convert add-borders=true ! video/x-raw(memory:D3D11Memory),format=RGBA,width=640,height=360 ! d3d11download ! video/x-raw,format=RGBA ! appsink name=camera_view max-buffers=1 drop=true sync=false async=false wait-on-eos=false enable-last-sample=false"
        } else {
            ""
        };
        #[cfg(not(target_os = "macos"))]
        let processing = format!(
            "queue name=entry max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream ! {camera_decode}{frames} ! clocksync ! tee name=raw raw. ! queue name=encoder_queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! {} name=hardware bitrate={} gop-size={} ! {media_type},profile={profile} ! {framing} ! appsink name=encoded max-buffers=2 sync=false raw. ! queue name=preview_gate max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! d3d11convert add-borders=true ! video/x-raw(memory:D3D11Memory),format=NV12,width=960,height=540 ! d3d11download ! video/x-raw,format=NV12 ! videoconvert ! video/x-raw,format=I420 ! jpegenc quality=85 ! appsink name=preview max-buffers=1 drop=true sync=false async=false wait-on-eos=false{camera_view}",
            encoder.factory,
            rate.effective(None) / 1000,
            mode.fps
        );
        #[cfg(target_os = "macos")]
        let (cadence, camera_view) = if source.is_camera() {
            (
                "videorate max-duplication-time=100000000".to_owned(),
                " raw. ! queue name=camera_view_gate max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! videoconvert ! videoscale add-borders=true ! video/x-raw,format=RGBA,width=640,height=360 ! appsink name=camera_view max-buffers=1 drop=true sync=false async=false wait-on-eos=false enable-last-sample=false",
            )
        } else {
            (
                format!(
                    "imagefreeze is-live=true allow-replace=true ! videorate drop-only=true max-rate={}",
                    mode.fps
                ),
                "",
            )
        };
        // Packed UYVY avoids vtenc’s CVPixelBufferCreateWithPlanarBytes path,
        // which rejects NV12 with kCVReturnInvalidArgument on macOS 27.3.
        #[cfg(target_os = "macos")]
        let processing = format!(
            "queue name=entry max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream ! {cadence} ! videoconvert ! videoscale add-borders=true ! video/x-raw,format=UYVY,width={},height={},framerate={}/1 ! tee name=raw raw. ! queue name=encoder_queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! {} name=hardware bitrate={} max-keyframe-interval={} realtime=true allow-frame-reordering=false ! {media_type},profile={profile} ! {framing} ! appsink name=encoded max-buffers=2 sync=false raw. ! queue name=preview_gate max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! videoscale add-borders=true ! video/x-raw,width=960,height=540 ! videoconvert ! video/x-raw,format=I420 ! jpegenc quality=85 ! appsink name=preview max-buffers=1 drop=true sync=false async=false wait-on-eos=false{camera_view}",
            mode.width,
            mode.height,
            mode.fps,
            encoder.factory,
            rate.effective(None) / 1000,
            mode.fps
        );
        let pipeline = gst::parse::launch(&processing)
            .context("Could not create the GPU encoding pipeline.")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Invalid encoding pipeline."))?;
        #[cfg(target_os = "macos")]
        let input = crate::macos::input(source)?;
        #[cfg(not(target_os = "macos"))]
        let input = match source.target {
            #[cfg(windows)]
            Target::Camera(ref camera) => camera
                .device
                .create_element(None)
                .context("Could not open the selected camera.")?,
            Target::Pattern => gst::ElementFactory::make("d3d11testsrc")
                .property("is-live", true)
                .build()
                .context("GPU test source is unavailable.")?,
            Target::MonitorDxgi(handle) => gst::ElementFactory::make("d3d11screencapturesrc")
                .property_from_str("capture-api", "dxgi")
                .property("monitor-handle", handle)
                .property("show-cursor", true)
                .build()
                .context("Monitor capture is unavailable.")?,
            Target::Monitor(handle) => gst::ElementFactory::make("d3d11screencapturesrc")
                .property_from_str("capture-api", "wgc")
                .property("monitor-handle", handle)
                .property("show-cursor", true)
                .build()
                .context("Windows Graphics Capture is unavailable.")?,
            Target::Window { handle, .. } => gst::ElementFactory::make("d3d11screencapturesrc")
                .property_from_str("capture-api", "wgc")
                .property("window-handle", handle)
                .property("show-cursor", true)
                .build()
                .context("Windows Graphics Capture is unavailable.")?,
        };
        pipeline.add(&input)?;
        let entry = pipeline
            .by_name("entry")
            .context("Missing capture queue.")?;
        let link = || {
            #[cfg(windows)]
            if let Target::Camera(camera) = &source.target {
                return input.link_filtered(&entry, &camera.caps);
            }
            if matches!(source.target, Target::Pattern) {
                // A high-resolution fixture must originate at that size, rather than
                // accidentally qualifying an upscaled default test texture.
                let caps = gst::Caps::builder("video/x-raw");
                #[cfg(not(target_os = "macos"))]
                let caps = caps.features(["memory:D3D11Memory"]);
                input.link_filtered(
                    &entry,
                    &caps
                        .field("width", source.info.width as i32)
                        .field("height", source.info.height as i32)
                        .field("framerate", gst::Fraction::new(mode.fps as i32, 1))
                        .build(),
                )
            } else {
                input.link(&entry)
            }
        };
        link().context("Capture source could not connect to GPU conversion.")?;
        let enabled = rate.diagnostic_enabled.clone();
        let overruns = rate.capture_overruns.clone();
        entry.connect("overrun", false, move |_| {
            if enabled.load(Ordering::Relaxed) {
                overruns.fetch_add(1, Ordering::Relaxed);
            }
            None
        });
        let hardware = pipeline
            .by_name("hardware")
            .context("Missing hardware encoder.")?;
        if encoder.factory.starts_with("vtenc_") {
            // The _hw factories require VideoToolbox hardware; no software fallback.
        } else if encoder.factory.starts_with("nv") {
            hardware.set_property_from_str("preset", "p4");
            hardware.set_property_from_str("tune", "ultra-low-latency");
            hardware.set_property_from_str("rc-mode", "cbr");
            hardware.set_property("bframes", 0_u32);
            hardware.set_property("zerolatency", true);
            if hardware.find_property("vbv-buffer-size").is_some() {
                // A temporary viewer cap must not size the buffer for the
                // entire publication. Feedback can recover without reinitializing NVENC.
                hardware.set_property("vbv-buffer-size", nvenc_vbv_kbits(mode.bitrate, mode.fps));
            }
        } else {
            hardware.set_property_from_str(
                "usage",
                if encoder.codec == Codec::Av1 {
                    "low-latency"
                } else {
                    "ultra-low-latency"
                },
            );
            hardware.set_property_from_str("rate-control", "cbr");
        }
        for (pad, count) in [
            (input.static_pad("src"), rate.capture_frames.clone()),
            (hardware.static_pad("sink"), rate.encoder_inputs.clone()),
        ] {
            let enabled = rate.diagnostic_enabled.clone();
            pad.context("Missing diagnostic pad.")?.add_probe(
                gst::PadProbeType::BUFFER,
                move |_, _| {
                    if enabled.load(Ordering::Relaxed) {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                    gst::PadProbeReturn::Ok
                },
            );
        }
        let sink = pipeline
            .by_name("encoded")
            .context("Missing encoded frame sink.")?
            .downcast::<AppSink>()
            .map_err(|_| anyhow::anyhow!("Invalid frame sink."))?;
        // Keep the publication and preview branch live while dropping frames
        // before the encoder queue. The branch must not wait for video preroll.
        let raw_frame_seen = Arc::new(AtomicBool::new(false));
        if let Some(demand) = &screen_demand {
            sink.set_property("async", false);
            let demand = demand.clone();
            let seen = raw_frame_seen.clone();
            pipeline
                .by_name("encoder_queue")
                .and_then(|queue| queue.static_pad("sink"))
                .context("Missing screen encoder gate.")?
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    seen.store(true, Ordering::Relaxed);
                    if demand.load(Ordering::Acquire) {
                        gst::PadProbeReturn::Ok
                    } else {
                        gst::PadProbeReturn::Drop
                    }
                });
        }
        let gate = preview.gate;
        pipeline
            .by_name("preview_gate")
            .and_then(|element| element.static_pad("sink"))
            .context("Missing preview gate.")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if gate.take() {
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            });
        let preview_sink = pipeline
            .by_name("preview")
            .context("Missing preview sink.")?
            .downcast::<AppSink>()
            .map_err(|_| anyhow::anyhow!("Invalid preview sink."))?;
        let camera_feed = source
            .is_camera()
            .then(|| CameraFeed::new(&pipeline).map(Arc::new))
            .transpose()?;
        let epoch_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_micros()
            .min(i64::MAX as u128) as i64;
        #[cfg(target_os = "macos")]
        let capture = crate::macos::video(&pipeline, source, mode.width, mode.height, mode.fps)?;
        let mut encoding = Self {
            #[cfg(target_os = "macos")]
            _capture: capture,
            pipeline,
            sink,
            encoder: hardware,
            mode,
            codec: encoder.codec,
            first: None,
            epoch_us,
            capture: source.clone(),
            preview_sink,
            screen_demand,
            raw_frame_seen,
            previews: preview.latest,
            camera_feed,
            rate,
        };
        ensure!(!stop.load(Ordering::Acquire), "Capture was cancelled.");
        encoding
            .pipeline
            .set_state(gst::State::Playing)
            .context("Hardware capture could not start.")?;
        let started = Instant::now();
        while !stop.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(8) {
            encoding.check_bus()?;
            if encoding.screen_demand.is_some() {
                if encoding.raw_frame_seen.load(Ordering::Relaxed) {
                    encoding.validate_dimensions()?;
                    return Ok(encoding);
                }
                std::thread::sleep(Duration::from_millis(25));
            } else if let Some(sample) = encoding
                .sink
                .try_pull_sample(gst::ClockTime::from_mseconds(50))
            {
                encoding.validate_dimensions()?;
                encoding.first = Some(sample);
                return Ok(encoding);
            }
        }
        bail!("Capture was cancelled or the source did not produce a frame.")
    }

    fn check_bus(&self) -> Result<()> {
        #[cfg(target_os = "macos")]
        if let Some(capture) = &self._capture {
            capture.check()?;
        }
        if let Some(bus) = self.pipeline.bus() {
            while let Some(message) = bus.pop() {
                match message.view() {
                    gst::MessageView::Error(_) => bail!(
                        "The capture source or GPU encoder stopped. Refresh sources and try again."
                    ),
                    gst::MessageView::Eos(_) => bail!("The capture source ended."),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn validate_dimensions(&self) -> Result<()> {
        // Windows Graphics Capture and macOS ScreenCaptureKit fit resized input
        // into the negotiated stream without tearing down an active share.
        if matches!(
            self.capture.target,
            Target::Window { .. } | Target::Monitor(_)
        ) {
            return Ok(());
        }

        let caps = self
            .pipeline
            .by_name("entry")
            .and_then(|entry| entry.static_pad("sink"))
            .and_then(|pad| pad.current_caps())
            .context("Capture dimensions are unavailable.")?;
        let caps = caps
            .structure(0)
            .context("Capture dimensions are unavailable.")?;
        let width = caps.get::<i32>("width").unwrap_or(0);
        let height = caps.get::<i32>("height").unwrap_or(0);
        ensure!(
            width >= self.mode.width as i32 && height >= self.mode.height as i32,
            "Source is smaller than the selected stream resolution. Choose a smaller resolution and share again."
        );
        Ok(())
    }

    fn keyframe(&self, count: u32) {
        self.sink.send_event(
            gstreamer_video::UpstreamForceKeyUnitEvent::builder()
                .all_headers(true)
                .count(count)
                .build(),
        );
    }

    pub fn run(
        mut self,
        source: Option<NativeVideoSource>,
        stop: Arc<AtomicBool>,
        metrics: Arc<Mutex<Metrics>>,
        frame_limit: Option<u64>,
    ) -> Result<Metrics> {
        let started = Instant::now();
        let mut last_frame = Instant::now();
        let mut last_report = Instant::now();
        let mut last_raw_frame = Instant::now();
        let mut was_sending = false;
        let mut counters = Metrics {
            encoder_bitrate: self.encoder.property::<u32>("bitrate") as u64 * 1000,
            ..Default::default()
        };
        let mut keyframe_count = 0;
        let mut feedback = None;
        let mut budget = EncoderBudget::new(counters.encoder_bitrate);
        let factory = self.encoder.factory();
        let reinitializing = factory
            .as_ref()
            .is_some_and(|f| f.name().starts_with("amf"));
        let nvenc_vbv = factory.as_ref().is_some_and(|f| f.name().starts_with("nv"))
            && self.encoder.find_property("vbv-buffer-size").is_some();
        let mut amf_budget =
            ReinitializingBudget::new(counters.encoder_bitrate, self.rate.requested());
        let mut first_feedback = false;
        let mut last_rate_update = Instant::now();
        let mut reported_bytes = 0;
        let mut reported_frames = 0;
        let mut waiting_for_key = true;
        let mut last_key_request = Instant::now() - Duration::from_secs(1);
        let mut validator = LiveValidator::start(self.capture.clone(), stop.clone())?;
        while !stop.load(Ordering::Acquire) {
            self.check_bus()?;
            if let Some(sample) = self.preview_sink.try_pull_sample(gst::ClockTime::ZERO)
                && let Some(buffer) = sample.buffer()
                && let Ok(bytes) = buffer.map_readable()
                && bytes.len() <= preview::MAX_BYTES
                && let Ok(mut latest) = self.previews.lock()
            {
                counters.preview_frames += 1;
                *latest = Some(Frame {
                    sequence: latest
                        .as_ref()
                        .map_or(1, |frame| frame.sequence.saturating_add(1)),
                    bytes: bytes.to_vec(),
                });
            }
            let sending = self
                .screen_demand
                .as_ref()
                .is_none_or(|demand| demand.load(Ordering::Acquire));
            if self.raw_frame_seen.swap(false, Ordering::Relaxed) {
                last_raw_frame = Instant::now();
            }
            if !sending {
                ensure!(
                    last_raw_frame.elapsed() < Duration::from_secs(8),
                    "Capture stopped producing frames."
                );
                last_frame = Instant::now();
                waiting_for_key = true;
            }
            let resumed = sending && !was_sending;
            if sending && let Some(source) = &source {
                if source.take_keyframe_request()
                    || resumed
                    || (waiting_for_key && last_key_request.elapsed() >= Duration::from_millis(500))
                {
                    keyframe_count += 1;
                    self.keyframe(keyframe_count);
                    last_key_request = Instant::now();
                }
                if let Some(target) = source.take_rate_control_request() {
                    first_feedback = feedback.is_none();
                    feedback = Some(target.target_bitrate_bps);
                }
            }
            was_sending = sending;
            counters.congestion_bps = feedback;
            let requested = self.rate.requested();
            let user_changed =
                counters.requested_bitrate != 0 && requested != counters.requested_bitrate;
            if sending && nvenc_vbv && (resumed || user_changed || counters.requested_bitrate == 0)
            {
                let buffer_kbits = nvenc_vbv_kbits(requested, self.mode.fps);
                if self.encoder.property::<u32>("vbv-buffer-size") != buffer_kbits {
                    self.encoder.set_property("vbv-buffer-size", buffer_kbits);
                }
            }
            if sending
                && (resumed
                    || first_feedback
                    || requested != counters.requested_bitrate
                    || last_rate_update.elapsed() >= Duration::from_secs(1))
            {
                // AMF can internally reconfigure on property changes. Coalesce
                // periodic BWE updates; user edits and first feedback apply now.
                let effective = if reinitializing {
                    amf_budget.update(&self.rate, feedback, started.elapsed())
                } else {
                    budget.update(&self.rate, feedback)
                } / 1000
                    * 1000;
                if effective != counters.encoder_bitrate {
                    self.encoder
                        .set_property("bitrate", (effective / 1000) as u32);
                    counters.encoder_bitrate = effective;
                    counters.encoder_bitrate_changes += 1;
                }
                last_rate_update = Instant::now();
                first_feedback = false;
            }
            counters.requested_bitrate = requested;
            if sending && user_changed {
                // A hardware reconfiguration can change codec headers. Resume
                // on a fresh self-contained frame instead of feeding old queued
                // reference frames across the live edit to the decoder.
                keyframe_count += 1;
                self.keyframe(keyframe_count);
                waiting_for_key = true;
                last_key_request = Instant::now();
            }
            let sample = self
                .first
                .take()
                .or_else(|| self.sink.try_pull_sample(gst::ClockTime::from_mseconds(50)));
            if let Some(sample) = sample.filter(|_| {
                sending
                    && self
                        .screen_demand
                        .as_ref()
                        .is_none_or(|demand| demand.load(Ordering::Acquire))
            }) {
                last_frame = Instant::now();
                let buffer = sample
                    .buffer()
                    .context("Encoder returned an empty buffer.")?;
                let payload = buffer
                    .map_readable()
                    .context("Could not read encoded GPU output.")?;
                let key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
                counters.frames += 1;
                counters.bytes += payload.len() as u64;
                if let Some(source) = &source
                    && (key || !waiting_for_key)
                {
                    let timestamp_us = self.epoch_us.saturating_add(
                        buffer
                            .pts()
                            .or(buffer.dts())
                            .map(|pts| pts.useconds())
                            .unwrap_or_else(|| started.elapsed().as_micros() as u64)
                            .min(i64::MAX as u64) as i64,
                    );
                    let accepted = source.capture_encoded_frame(&EncodedVideoFrame {
                        codec: match self.codec {
                            Codec::Av1 => EncodedVideoCodec::AV1,
                            Codec::H265 => EncodedVideoCodec::H265,
                            Codec::H264 => EncodedVideoCodec::H264,
                        },
                        payload: &payload,
                        timestamp_us,
                        frame_type: if key {
                            EncodedFrameType::Key
                        } else {
                            EncodedFrameType::Delta
                        },
                        resolution: VideoResolution {
                            width: self.mode.width,
                            height: self.mode.height,
                        },
                        frame_metadata: None,
                    });
                    waiting_for_key = !accepted;
                    if accepted {
                        counters.accepted += 1;
                    }
                }
            } else if sending {
                ensure!(
                    last_frame.elapsed() < Duration::from_secs(8),
                    "Capture stopped producing frames."
                );
            }
            counters.elapsed_seconds = started.elapsed().as_secs_f64();
            if self.screen_demand.is_none() {
                counters.fps = counters.frames as f64 / counters.elapsed_seconds.max(0.001);
            }
            if last_report.elapsed() >= Duration::from_millis(500) {
                validator.check()?;
                self.validate_dimensions()?;
                counters.encoded_bps = ((counters.bytes - reported_bytes) as f64 * 8.0
                    / last_report.elapsed().as_secs_f64())
                    as u64;
                if self.screen_demand.is_some() {
                    counters.fps = (counters.frames - reported_frames) as f64
                        / last_report.elapsed().as_secs_f64();
                }
                reported_bytes = counters.bytes;
                reported_frames = counters.frames;
                if self.rate.diagnostic_enabled.load(Ordering::Relaxed) {
                    counters.capture_queue_frames = self
                        .pipeline
                        .by_name("entry")
                        .map(|q| q.property::<u32>("current-level-buffers"));
                    counters.encoder_queue_frames = self
                        .pipeline
                        .by_name("encoder_queue")
                        .map(|q| q.property::<u32>("current-level-buffers"));
                } else {
                    counters.capture_queue_frames = None;
                    counters.encoder_queue_frames = None;
                }
                if let Ok(mut snapshot) = metrics.lock() {
                    *snapshot = counters.clone();
                }
                last_report = Instant::now();
            }
            if frame_limit.is_some_and(|limit| counters.frames >= limit) {
                break;
            }
        }
        if let Ok(mut snapshot) = metrics.lock() {
            *snapshot = counters.clone();
        }
        self.pipeline
            .set_state(gst::State::Null)
            .context("Native capture did not stop cleanly.")?;
        let (result, state, _) = self.pipeline.state(gst::ClockTime::from_seconds(3));
        result.context("Native capture did not stop cleanly.")?;
        ensure!(
            state == gst::State::Null,
            "Native capture is still stopping."
        );
        Ok(counters)
    }
}

impl Encoder {
    pub fn supports(&self, mode: Mode) -> bool {
        let Some(factory) = gst::ElementFactory::find(&self.factory) else {
            return false;
        };
        let caps = gst::Caps::builder("video/x-raw");
        #[cfg(not(target_os = "macos"))]
        let caps = caps.features(["memory:D3D11Memory"]);
        let caps = caps
            .field("format", "NV12")
            .field("width", mode.width as i32)
            .field("height", mode.height as i32)
            .field("framerate", gst::Fraction::new(mode.fps as i32, 1))
            .build();
        factory.static_pad_templates().iter().any(|template| {
            template.direction() == gst::PadDirection::Sink && template.caps().can_intersect(&caps)
        })
    }
}

#[cfg(test)]
mod camera_view_tests {
    use super::*;

    #[test]
    fn camera_view_stops_receiving_without_a_visible_consumer() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,format=RGBA,width=64,height=36,framerate=30/1 ! queue name=camera_view_gate max-size-buffers=1 leaky=downstream ! appsink name=camera_view max-buffers=1 drop=true sync=false async=false",
        )?.downcast::<gst::Pipeline>().expect("camera view pipeline");
        let feed = CameraFeed::new(&pipeline)?;
        pipeline.set_state(gst::State::Playing)?;
        let result = (|| -> Result<()> {
            let timeout = gst::ClockTime::from_mseconds(150);
            let wait_for_frame = || {
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    if let Some(sample) = feed.next_sample() {
                        return Some(sample);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                None
            };
            ensure!(
                feed.sink.try_pull_sample(timeout).is_none(),
                "Hidden camera view received a frame"
            );
            let sample = wait_for_frame().context("First camera view frame")?;
            assert_eq!(
                crate::video_image::camera_image(&sample).unwrap().size,
                [64, 36]
            );
            // A closed view can leave one buffered frame, but it must stop
            // receiving new frames after the presentation lease expires.
            std::thread::sleep(Duration::from_millis(350));
            feed.sink.try_pull_sample(gst::ClockTime::ZERO);
            ensure!(
                feed.sink.try_pull_sample(timeout).is_none(),
                "Camera view kept receiving after the lease expired"
            );
            ensure!(wait_for_frame().is_some(), "Camera view did not resume");
            Ok(())
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }

    #[test]
    fn validation_tracker_retries_transient_errors_from_first_probe_start() {
        let start = Instant::now();
        let mut tracker = ValidationTracker::new(Duration::from_secs(6));
        // First 2-second timeout starts at t=0 and finishes at t=2.
        assert!(
            tracker
                .record_probe(
                    sources::Validation::TransientError,
                    start,
                    start + Duration::from_secs(2),
                )
                .is_ok()
        );
        // Deadline is measured from first probe start (t=0), so t=5 is still ok,
        // and t=6 trips check_deadline immediately without waiting for another timeout.
        assert!(
            tracker
                .check_deadline(start + Duration::from_secs(5))
                .is_ok()
        );
        assert!(
            tracker
                .check_deadline(start + Duration::from_secs(6))
                .is_err()
        );
        // A Valid probe landing after the deadline has expired must not clear it.
        let mut expired = ValidationTracker::new(Duration::from_secs(6));
        assert!(
            expired
                .record_probe(
                    sources::Validation::TransientError,
                    start,
                    start + Duration::from_secs(2),
                )
                .is_ok()
        );
        assert!(
            expired
                .record_probe(
                    sources::Validation::Valid,
                    start + Duration::from_secs(5),
                    start + Duration::from_secs(6),
                )
                .is_err()
        );
        // Recovery before the deadline resets the transient error deadline.
        assert!(
            tracker
                .record_probe(
                    sources::Validation::Valid,
                    start + Duration::from_secs(5),
                    start + Duration::from_secs(5),
                )
                .is_ok()
        );
        assert!(
            tracker
                .check_deadline(start + Duration::from_secs(12))
                .is_ok()
        );
        // Confirmed missing source fails immediately without waiting for the deadline.
        let mut confirmed = ValidationTracker::new(Duration::from_secs(6));
        assert!(
            confirmed
                .record_probe(sources::Validation::Missing, start, start)
                .is_err()
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_imagefreeze_keeps_frames_flowing_while_capture_source_pauses() -> Result<()> {
        gst::init()?;
        let pipeline = gst::parse::launch(
            "appsrc name=capture ! queue name=entry max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream ! imagefreeze is-live=true allow-replace=true ! videorate drop-only=true max-rate=30 ! videoconvert ! videoscale add-borders=true ! video/x-raw,format=NV12,width=320,height=180,framerate=30/1 ! tee name=raw raw. ! queue name=encoder_queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! appsink name=encoded max-buffers=2 drop=true sync=false",
        )?
        .downcast::<gst::Pipeline>()
        .expect("macOS imagefreeze test pipeline");
        let appsrc = pipeline
            .by_name("capture")
            .and_downcast::<gstreamer_app::AppSrc>()
            .context("Missing appsrc")?;
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "BGRA")
            .field("width", 320_i32)
            .field("height", 180_i32)
            .field("framerate", gst::Fraction::new(30, 1))
            .build();
        crate::macos::configure_appsrc(&appsrc, &caps);
        let raw_seen = Arc::new(AtomicBool::new(false));
        let seen = raw_seen.clone();
        pipeline
            .by_name("encoder_queue")
            .and_then(|queue| queue.static_pad("sink"))
            .context("Missing encoder queue pad")?
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                seen.store(true, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let sink = pipeline
            .by_name("encoded")
            .and_downcast::<AppSink>()
            .context("Missing appsink")?;
        let result = (|| -> Result<()> {
            pipeline.set_state(gst::State::Playing)?;
            // Push a single frame (simulating capture before minimizing a window) and then pause upstream.
            appsrc
                .push_buffer(gst::Buffer::from_mut_slice(vec![128_u8; 320 * 180 * 4]))
                .map_err(|_| anyhow::anyhow!("Failed to push initial frame"))?;
            ensure!(
                sink.try_pull_sample(gst::ClockTime::from_seconds(2))
                    .is_some(),
                "Initial frame did not reach sink"
            );
            // Wait with no new upstream frames, then confirm both the unwatched probe and sink stay active.
            std::thread::sleep(Duration::from_millis(600));
            raw_seen.store(false, Ordering::Relaxed);
            while sink.try_pull_sample(gst::ClockTime::ZERO).is_some() {}
            ensure!(
                sink.try_pull_sample(gst::ClockTime::from_seconds(2))
                    .is_some(),
                "imagefreeze stopped emitting frames after source paused"
            );
            ensure!(
                raw_seen.load(Ordering::Relaxed),
                "Unwatched raw_frame_seen probe did not fire while source was paused"
            );
            Ok(())
        })();
        let _ = pipeline.set_state(gst::State::Null);
        result
    }
}

#[cfg(all(test, windows))]
mod screen_tests {
    use super::*;

    #[test]
    #[ignore = "Requires the Windows D3D11 runtime; run explicitly on local hardware"]
    fn capture_resize_fits_new_frames_into_the_existing_stream() -> Result<()> {
        gst::init()?;
        let source = Source {
            target: Target::Monitor(0),
            ..crate::sources::fixture()
        };
        let frames = gpu_frames(
            &source,
            Mode {
                width: 640,
                height: 360,
                fps: 30,
                bitrate: 1_000_000,
            },
        );
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc is-live=true pattern=white ! capsfilter name=geometry ! d3d11upload ! {frames} ! d3d11download ! video/x-raw,format=NV12 ! appsink name=sink max-buffers=1 drop=true sync=false"
        ))?
        .downcast::<gst::Pipeline>()
        .expect("Resize test pipeline");
        let geometry = pipeline.by_name("geometry").context("Resize test caps")?;
        let sink = pipeline
            .by_name("sink")
            .and_downcast::<AppSink>()
            .context("Resize test sink")?;
        let set_dimensions = |width, height| {
            geometry.set_property(
                "caps",
                gst::Caps::builder("video/x-raw")
                    .field("width", width)
                    .field("height", height)
                    .build(),
            );
        };
        set_dimensions(640, 360);
        let result = (|| -> Result<()> {
            pipeline.set_state(gst::State::Playing)?;
            let check_frame = |pillarboxed: bool| -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(4);
                while Instant::now() < deadline {
                    let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(50))
                    else {
                        continue;
                    };
                    let info = gstreamer_video::VideoInfo::from_caps(
                        sample.caps().context("Resize test output caps")?,
                    )?;
                    ensure!(
                        (info.width(), info.height()) == (640, 360),
                        "Output size changed"
                    );
                    let pixels = sample
                        .buffer()
                        .context("Resize test frame")?
                        .map_readable()?;
                    let middle = info.stride()[0] as usize * 180;
                    if pixels[middle + 320] > 200 && (pixels[middle + 16] < 32) == pillarboxed {
                        return Ok(());
                    }
                }
                bail!("Expected resized pixels and borders in the stream frame");
            };
            check_frame(false)?;
            set_dimensions(320, 240);
            check_frame(true)?;
            set_dimensions(640, 360);
            check_frame(false)
        })();
        pipeline.set_state(gst::State::Null)?;
        result
    }
}
